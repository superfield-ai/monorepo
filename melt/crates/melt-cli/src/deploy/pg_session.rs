//! The supervisor that keeps a `melt deploy` rotation broker's CCSD session alive (feature
//! `melt-deploy-pg-broker-session-renewal`, ccsd ADR 0013 step 8 and ADR 0014 section 4a, ADR 0035).
//!
//! A session lasts at most 60 seconds, and core forgets every session when it restarts. Nothing but CCSD's fastenv
//! watcher renews one, and a broker that `melt deploy` starts has no watcher. So `melt deploy` starts one detached
//! process per `pg_rotation:` declaration, `melt deploy pg-supervise <spec> <role>`, as the same UID that deployed.
//! It does three things:
//!
//! 1. Renews the broker's session every 20 seconds (`SessionRenew`, which the session's owner may send).
//! 2. When core refuses the renewal (a restarted core answers refusal 12), binds a new session as the CCSD
//!    administrator and starts the broker again on it. The old broker is ended only after the bind succeeds.
//! 3. When neither works, ends the broker at the session's expiry and records the failure. `melt deploy status`
//!    prints it by name. The supervisor keeps trying to rebind, so a core that comes back serves again with no
//!    manual step.
//!
//! The supervisor holds no secret. It sends the session id and the binding the deploy derived, and the broker
//! still gets every password from core.
//!
//! Not built: a supervisor that survives a reboot (nothing restarts it, and `melt deploy status` says so by name),
//! and a separate broker UID.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use melt_cred::ccsd::{CcsdClient, CcsdError};

use super::pg_rotation::{
    binding_of, launch, live_pid, pid_file, session_file, state_dir, PgRotationSpec,
    BROKER_PROGRAM, SESSION_SECS,
};
use super::Spec;

/// A renewal sooner than this after the last is refused by core (`RENEW_MIN_INTERVAL_SECS`).
const RENEW_EVERY: Duration = Duration::from_secs(20);
/// How often the supervisor wakes to check the broker, a due renewal, or a retry.
const TICK: Duration = Duration::from_secs(1);
/// A renewal call gives up after this long, so a hung core costs less than the session's 60 seconds.
const RENEW_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// Core's refusals for a renewal that came too early (8) or would not extend the window (9). Not a failure.
const TOO_EARLY: [u16; 2] = [8, 9];

static SPEC_FILE: OnceLock<PathBuf> = OnceLock::new();

/// `melt deploy <spec>` records the spec's own path, so the supervisor it starts reads the same file.
pub(super) fn remember_spec_file(file: Option<&String>) {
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

/// The pid of a running supervisor for `d`, read from its pid file and checked against its command line.
fn supervisor_pid(spec: &Spec, d: &PgRotationSpec) -> Option<i32> {
    let file = supervisor_pid_file(spec, d);
    let pid = live_pid(&file, "")?;
    let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
    args.iter().any(|a| *a == b"pg-supervise").then_some(pid)
}

/// The state the supervisor last recorded: `ok`, `degraded` or `failed`, when, the last renewal, and why.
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

fn read_session(spec: &Spec, d: &PgRotationSpec) -> Result<([u8; 16], [u8; 16]), String> {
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
    /// Core could not be asked. Retry: the session may still be live.
    Unreachable(String),
    /// Core answered and refused: the session is unknown, expired or denied. Bind a new one.
    Refused(String),
}

fn renew(d: &PgRotationSpec, session: [u8; 16], incarnation: [u8; 16]) -> Renewal {
    let (service_id, digest) = binding_of(d);
    let mut c = match CcsdClient::connect(&d.ccsd_socket, RENEW_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return Renewal::Unreachable(format!("cannot reach the CCSD daemon: {e}")),
    };
    match c.session_renew(session, incarnation, service_id, digest, now_unix()) {
        Ok(_) => Renewal::Renewed,
        Err(CcsdError::RuntimeRefused { code, .. }) if TOO_EARLY.contains(&code) => {
            Renewal::TooEarly
        }
        Err(CcsdError::Io(e)) => Renewal::Unreachable(format!("the renewal call failed: {e}")),
        Err(e) => Renewal::Refused(format!("CCSD refused the session renewal: {e}")),
    }
}

/// The supervisor loop. Returns only when its own state cannot be read.
pub(super) fn supervise(spec: &Spec, role: &str) -> Result<(), String> {
    let d = spec
        .pg_rotation
        .iter()
        .find(|d| d.role == role)
        .ok_or_else(|| format!("the spec declares no pg_rotation role {role}"))?;
    let (mut session, mut incarnation) = read_session(spec, d)?;
    let me = std::process::id();
    let _ = fs::write(supervisor_pid_file(spec, d), format!("{me}\n"));
    // The deploy bound this session moments ago, so it has its whole bound left.
    let mut expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
    let mut last_renewed = now_unix();
    let mut last_renew: Option<Instant> = None;
    let mut need_rebind = false;
    let mut child: Option<std::process::Child> = None;
    let mut reason = String::new();
    write_status(spec, d, "ok", last_renewed, "session bound by this deploy");
    loop {
        if let Some(c) = child.as_mut() {
            if c.try_wait().is_ok_and(|s| s.is_some()) {
                child = None;
            }
        }
        if live_pid(&pid_file(spec, d), BROKER_PROGRAM).is_none() && !need_rebind {
            need_rebind = true;
            reason = "the broker is not running".into();
        }
        let due = need_rebind || last_renew.is_none_or(|t| t.elapsed() >= RENEW_EVERY);
        if due {
            let mut failure: Option<String> = None;
            if !need_rebind {
                match renew(d, session, incarnation) {
                    Renewal::Renewed | Renewal::TooEarly => {
                        last_renew = Some(Instant::now());
                        expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
                        last_renewed = now_unix();
                        write_status(spec, d, "ok", last_renewed, "session renewed");
                    }
                    Renewal::Unreachable(e) => failure = Some(e),
                    Renewal::Refused(e) => {
                        need_rebind = true;
                        reason = e;
                    }
                }
            }
            if need_rebind {
                match launch(spec, d, true) {
                    Ok(c) => {
                        child = Some(c);
                        (session, incarnation) = read_session(spec, d)?;
                        last_renew = Some(Instant::now());
                        expiry = Instant::now() + Duration::from_secs(SESSION_SECS);
                        last_renewed = now_unix();
                        need_rebind = false;
                        write_status(
                            spec,
                            d,
                            "ok",
                            last_renewed,
                            &format!("rebound a new session and restarted the broker ({reason})"),
                        );
                    }
                    Err(e) => failure = Some(format!("{reason}; the rebind failed: {e}")),
                }
            }
            if let Some(f) = failure {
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
                            "the session could not be renewed or rebound and the broker is stopped: {f}"
                        ),
                    );
                } else {
                    write_status(
                        spec,
                        d,
                        "degraded",
                        last_renewed,
                        &format!("the session is not renewed, retrying: {f}"),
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
    // SAFETY: kill on a pid whose command line names `pg-supervise`, read just above.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_file(supervisor_pid_file(spec, d));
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

/// Start the supervisor for a broker this deploy started, unless one runs. A broker with no recorded session was
/// started by hand, and is not this deploy's to renew: the line says so.
pub(super) fn ensure_supervisor(spec: &Spec, d: &PgRotationSpec) -> Result<Vec<String>, String> {
    if !session_file(spec, d).exists() {
        return Ok(vec![format!(
            "pg_rotation {}: the broker was not started by this deploy, so its session is not renewed",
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
        if supervisor_pid(spec, d) == Some(pid as i32) && status_file(spec, d).exists() {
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
    let recorded = fs::read_to_string(status_file(spec, d))
        .ok()
        .and_then(|t| parse_recorded(&t));
    let Some(r) = recorded else {
        return if session_file(spec, d).exists() {
            format!("pg_rotation {role}: FAILED: no session status is recorded, so the broker's session is not known to be renewed")
        } else {
            format!("pg_rotation {role}: no session supervisor (the broker was not started by this deploy, or none runs)")
        };
    };
    let Some(pid) = supervisor_pid(spec, d) else {
        return format!(
            "pg_rotation {role}: FAILED: the session supervisor is not running (it last recorded {} at unix {}: {}). The broker's session is no longer renewed, so it stops serving within {SESSION_SECS}s of the last renewal (unix {}). Run melt deploy again",
            r.state, r.at, r.detail, r.renewed
        );
    };
    let stale = now_unix().saturating_sub(r.at);
    match r.state.as_str() {
        "ok" if stale > SESSION_SECS => format!(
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
        "degraded" => format!(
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
    use super::*;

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
    fn a_session_id_must_be_32_hex_digits() {
        assert_eq!(unhex16(&"ab".repeat(16)), Some([0xab; 16]));
        assert_eq!(unhex16("abc"), None);
        assert_eq!(unhex16(&"zz".repeat(16)), None);
    }
}
