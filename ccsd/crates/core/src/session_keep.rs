//! `ccsd-ctl session keep`: an administrator's broker session that stays alive (feature
//! `ccsd-hand-bound-db-session-renewal`, ADR 0035, items 11 and 12).
//!
//! A session lasts at most 60 seconds and only its owner may renew it, or an administrator for it
//! (`OperatorSessionRenew`, item 14). [`run`] binds one as `ccsd-ctl session bind`
//! does, starts the broker command on it with `--session-id HEX --incarnation-id HEX` added at the end, and then
//! reads each renewal's answer through [`ccsd_protocol::renewal::judge`]:
//!
//! * It renews every 20 seconds while the broker runs. Core audits every renewal.
//! * A renewal core did not decide (core unreachable, a late observation, a reconcile pending) is asked again every
//!   second. The broker is stopped only once the session's time is over.
//! * A session that is over with no denial (unknown after an unclean restart, expired, or of an older policy) is
//!   replaced: a new session is bound, the old broker is ended after that bind succeeds, and the command starts
//!   again. A bind core refuses is tried again after 1 second, then twice as long each time up to 30 seconds,
//!   because core writes every try to its audit.
//! * A broker that exits is started again, on the same session while core still holds it: no sooner than 5 seconds
//!   after its last start, then twice as long each time up to 30 seconds while it keeps ending or not starting. A
//!   broker that ran for 30 seconds starts the count again. The session is renewed on time while a start waits.
//! * A denial ends the broker. Nothing is bound again, and the command stays up and does nothing more, so a service
//!   manager does not start it again by itself.
//!
//! No session is served without limit: every renewal is a record in core's journal, which is bounded and never
//! compacted (ADR 0035, "Consequences and limits").
//!
//! Separate accounts (item 14): when `owner_uid` is not this process's UID, the administrator's UID runs only this
//! command. It renews the session with `OperatorSessionRenew`, and core still checks every renewal as the owner's.
//! `run_as` names the account the broker command runs as, which is the broker's own and neither the administrator's
//! nor the owner's (`--run-as` of `ccsd-ctl`). Starting a process as another UID needs `CAP_SETUID` and `CAP_SETGID`,
//! or the start fails and names them.
//!
//! The broker is started with `PR_SET_PDEATHSIG` set to `SIGTERM`, so it ends with this process. No secret passes
//! through here: the broker asks core for the password of every connection.

use std::convert::Infallible;
use std::ffi::OsString;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ccsd_protocol::renewal::{judge, RenewRefusal};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

use crate::provider_client::CTL_CORE_TIMEOUT;
use crate::runtime::RENEW_MIN_INTERVAL_SECS;

/// The shortest session window [`run`] takes: a renewal is due after 20 seconds and needs time left to be late in.
pub const KEEP_MIN_LIFETIME_SECS: u64 = 30;

/// A renewal is due this long after the last extension.
const RENEW_EVERY: Duration = Duration::from_secs(RENEW_MIN_INTERVAL_SECS);
/// How often the loop looks at the broker and at the clock.
const TICK: Duration = Duration::from_millis(200);
/// How soon a call core did not decide is made again.
const RETRY: Duration = Duration::from_secs(1);
/// The longest wait between two binds that fail one after the other, and between two starts of a broker that keeps
/// ending or not starting. A broker that ran this long is no longer counted as one that keeps ending.
const BIND_PAUSE_MAX: Duration = Duration::from_secs(30);
/// A renewal gives up after this long, so a hung core costs less than the session's window. It is asked again. A bind
/// waits [`CTL_CORE_TIMEOUT`], as every other `ccsd-ctl` call does.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// A broker that exits sooner than this after its first start ends the command: its flags or its host are wrong.
const FIRST_START: Duration = Duration::from_secs(5);
/// The broker is started no sooner than this after its last start. The wait doubles while it keeps ending.
const RESTART_SPACING: Duration = Duration::from_secs(5);
/// How long the broker may take to end after `SIGTERM`.
const END_GRACE: Duration = Duration::from_secs(10);

/// What [`run`] binds, and the broker command it runs.
pub struct Keep {
    /// Core's socket.
    pub socket: PathBuf,
    /// The session's principal. When it is not this process's UID, this process is an administrator that renews for
    /// the owner (`OperatorSessionRenew`).
    pub owner_uid: u32,
    /// The UID and GID the broker command runs as, when it is not this process's own account.
    pub run_as: Option<(u32, u32)>,
    pub service_id: [u8; 16],
    pub digest: [u8; 32],
    pub path: String,
    pub tier: u8,
    pub lifetime_secs: u64,
    pub scopes: Vec<String>,
    pub destination: String,
    /// The broker program and its arguments, without the two session flags.
    pub program: Vec<OsString>,
}

#[derive(Clone, Copy)]
struct Held {
    session: [u8; 16],
    incarnation: [u8; 16],
}

/// What a renewal came to.
enum Answer {
    Extended(u64),
    /// Not due yet. Core holds the session.
    Alive,
    Over(String),
    Denied(String),
    Later(String),
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn say(line: impl std::fmt::Display) {
    eprintln!("ccsd-ctl: session keep: {line}");
}

fn random16() -> Result<[u8; 16], String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| format!("no CSPRNG: {e}"))?;
    Ok(b)
}

/// One request on a new connection, and core's reply to it, waited for at most `timeout`.
fn ask(k: &Keep, message: Message, timeout: Duration) -> Result<Message, String> {
    let at = k.socket.display();
    let unreachable = |e: std::io::Error| format!("cannot reach the ccsd at {at}: {e}");
    let mut stream = UnixStream::connect(&k.socket).map_err(unreachable)?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(unreachable)?;
    let request_id = random16()?;
    write_frame(
        &mut stream,
        &Frame {
            request_id,
            message,
        },
    )
    .map_err(unreachable)?;
    let reply =
        read_frame(&mut stream).map_err(|e| format!("the ccsd at {at} sent no reply: {e:?}"))?;
    match reply.message {
        Message::Error(code) => Err(format!("the ccsd at {at} answered {code:?}")),
        _ if reply.request_id != request_id => {
            Err(format!("the ccsd at {at} answered another request"))
        }
        m => Ok(m),
    }
}

/// Binds a new session as the administrator (`OperatorSessionBind`).
fn bind(k: &Keep) -> Result<Held, String> {
    let (incarnation, nonce) = (random16()?, random16()?);
    let reply = ask(
        k,
        Message::OperatorSessionBind {
            owner_uid: k.owner_uid,
            service_id: k.service_id,
            incarnation_id: incarnation,
            nonce,
            digest: k.digest,
            path: k.path.clone(),
            tier: k.tier,
            local_lifetime_secs: k.lifetime_secs,
            scopes: k.scopes.clone(),
            destination: k.destination.clone(),
        },
        CTL_CORE_TIMEOUT,
    )?;
    match reply {
        Message::SessionPrepared { session_id } => {
            say(format_args!(
                "bound a {}-second session {} on {} for UID {}",
                k.lifetime_secs,
                hex(&session_id),
                k.path,
                k.owner_uid
            ));
            Ok(Held {
                session: session_id,
                incarnation,
            })
        }
        Message::RuntimeRefused { code, reason } => {
            // Core's refusal 1 is `Unauthorized`: only an administrator binds.
            let hint = if code == 1 {
                ". It needs this UID as an --admin"
            } else {
                ""
            };
            Err(format!(
                "the ccsd at {} refused the session bind (refusal {code}): {reason}{hint}",
                k.socket.display()
            ))
        }
        other => Err(format!(
            "the session bind got an unexpected reply, message type {}",
            other.message_type()
        )),
    }
}

/// Renews `held` as its owner (`SessionRenew`).
fn renew(k: &Keep, held: &Held) -> Answer {
    let observed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // SAFETY: getuid has no preconditions.
    let message = if k.owner_uid != unsafe { libc::getuid() } {
        Message::OperatorSessionRenew {
            owner_uid: k.owner_uid,
            session_id: held.session,
            incarnation_id: held.incarnation,
            service_id: k.service_id,
            digest: k.digest,
            observed_at,
        }
    } else {
        Message::SessionRenew {
            session_id: held.session,
            incarnation_id: held.incarnation,
            service_id: k.service_id,
            digest: k.digest,
            observed_at,
        }
    };
    let reply = ask(k, message, CALL_TIMEOUT);
    match reply {
        Ok(Message::SessionRenewed { expires_at, .. }) => Answer::Extended(expires_at),
        Ok(Message::RuntimeRefused { code, reason }) => {
            let why = format!("the renewal was refused (refusal {code}): {reason}");
            match judge(code) {
                RenewRefusal::TooEarly => Answer::Alive,
                RenewRefusal::Over => Answer::Over(why),
                RenewRefusal::Denied => Answer::Denied(why),
                RenewRefusal::Later => Answer::Later(why),
            }
        }
        Ok(other) => Answer::Later(format!(
            "the renewal got an unexpected reply, message type {}",
            other.message_type()
        )),
        Err(why) => Answer::Later(why),
    }
}

/// Becomes `uid` and `gid` and nothing more, in the child before exec (ADR 0035, item 14): the supplementary groups
/// are dropped (std drops them only when the parent is root), the real, effective and saved IDs are set, and then every
/// capability the administrator's account passed on is cleared (ambient, permitted, effective, inheritable) with
/// `no_new_privs` set, so the broker can neither regain the administrator's account nor another. Only system calls
/// that are async-signal-safe run here. The parent-death signal is set last, since a credential change clears it.
///
/// # Safety
/// Call only from a `pre_exec` closure.
unsafe fn become_account(uid: u32, gid: u32) -> std::io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let ok = |r: libc::c_long| {
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    ok(libc::setgroups(0, std::ptr::null()) as libc::c_long)?;
    ok(libc::setresgid(gid, gid, gid) as libc::c_long)?;
    ok(libc::setresuid(uid, uid, uid) as libc::c_long)?;
    // PR_CAP_AMBIENT = 47, PR_CAP_AMBIENT_CLEAR_ALL = 4. An old kernel without it is no failure: it has no ambient set.
    let _ = libc::prctl(47, 4, 0, 0, 0);
    let mut head = Header {
        version: 0x2008_0522,
        pid: 0,
    };
    let zero = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    ok(libc::syscall(
        libc::SYS_capset,
        &mut head as *mut Header,
        zero.as_ptr(),
    ))?;
    ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) as libc::c_long)?;
    Ok(())
}

/// Starts the broker command on `held`.
fn start(k: &Keep, held: &Held) -> Result<Child, String> {
    let (program, args) = k
        .program
        .split_first()
        .ok_or("no broker command is given")?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .arg("--session-id")
        .arg(hex(&held.session))
        .arg("--incarnation-id")
        .arg(hex(&held.incarnation))
        .stdin(Stdio::null());
    let run_as = k.run_as;
    // SAFETY: the closure runs in the forked child before exec and calls only async-signal-safe system calls.
    unsafe {
        cmd.pre_exec(move || {
            if let Some((uid, gid)) = run_as {
                become_account(uid, gid)?;
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| {
        let hint = if k.run_as.is_some() {
            ". Running the broker as another UID needs CAP_SETUID and CAP_SETGID"
        } else {
            ""
        };
        format!("cannot start {}: {e}{hint}", program.to_string_lossy())
    })?;
    say(format_args!(
        "started {} (pid {}) on session {}",
        program.to_string_lossy(),
        child.id(),
        hex(&held.session)
    ));
    Ok(child)
}

/// `SIGTERM`, then `SIGKILL` after [`END_GRACE`], to the broker, if one runs.
fn end(broker: Option<Child>) {
    let Some(mut child) = broker else { return };
    if matches!(child.try_wait(), Ok(None)) {
        // SAFETY: kill on the pid of our own child, which is not reaped.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + END_GRACE;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Prints `why` once, until another reason or a success.
fn note(said: &mut String, why: String) {
    if *said != why {
        say(format_args!("{why}. Trying again"));
        *said = why;
    }
}

/// Binds the session, runs the broker on it and keeps both alive. It returns only when the first bind or the first
/// start of the broker fails. After that it runs until this process is ended.
pub fn run(k: &Keep) -> Result<Infallible, String> {
    // When core last extended or bound the session, taken before the call so the window is never overestimated.
    let mut extended = Instant::now();
    let mut held = bind(k)?;
    let mut broker = Some(start(k, &held)?);
    let mut started = Instant::now();
    let mut first_start = true;
    let mut next = extended + RENEW_EVERY;
    let mut said = String::new();
    // The first renewal of each session is printed. Core's audit holds every one.
    let mut announce = true;
    // The wait after a bind that fails.
    let mut pause = RETRY;
    // A broker that ended or did not start is started again no sooner than `restart_after`.
    let mut restart_after = started;
    let mut restart_pause = RESTART_SPACING;
    // The first renewal since the last known extension that core may have answered with no reply reaching here.
    let mut unanswered: Option<Instant> = None;
    let window = Duration::from_secs(k.lifetime_secs);
    loop {
        std::thread::sleep(TICK);
        if let Some(status) = broker.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
            if first_start && started.elapsed() < FIRST_START {
                return Err(format!("the broker exited at its first start ({status})"));
            }
            say(format_args!("the broker exited ({status})"));
            broker = None;
            if started.elapsed() >= BIND_PAUSE_MAX {
                restart_pause = RESTART_SPACING;
            }
            restart_after = started + restart_pause;
            restart_pause = (restart_pause * 2).min(BIND_PAUSE_MAX);
            next = next.min(restart_after);
        }
        if Instant::now() < next {
            continue;
        }
        let asked = Instant::now();
        let mut over = None;
        let mut later = None;
        let mut wait = RETRY;
        match renew(k, &held) {
            Answer::Extended(expires_at) => {
                extended = asked;
                unanswered = None;
                said.clear();
                if std::mem::take(&mut announce) {
                    say(format_args!(
                        "renewed session {}, which now ends at unix {expires_at}. It is renewed every {} seconds",
                        hex(&held.session),
                        RENEW_EVERY.as_secs()
                    ));
                }
            }
            // Core extended it less than a renewal period ago. When the reply of that renewal was lost, it was
            // sent no earlier than the first one with no reply, so the next one is due a period after that.
            Answer::Alive => {
                let floor = unanswered.take().or_else(|| asked.checked_sub(RENEW_EVERY));
                extended = floor.map_or(extended, |t| t.max(extended));
            }
            Answer::Over(why) => over = Some(why),
            Answer::Later(why) => {
                unanswered.get_or_insert(asked);
                later = Some(why);
            }
            Answer::Denied(why) => {
                end(broker.take());
                say(format_args!(
                    "{why}. CCSD denies session {}. The broker is stopped and no new session is bound. Check the denial, then stop this command",
                    hex(&held.session)
                ));
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
        }
        if later.is_none() && (over.is_some() || broker.is_none()) {
            // A replaced session restarts the broker after the spacing alone. A broker that ended waits its turn.
            let may_start = if over.is_some() {
                started + RESTART_SPACING
            } else {
                restart_after
            };
            let now = Instant::now();
            if now < may_start {
                next = may_start.min(extended + RENEW_EVERY).max(now + RETRY);
                continue;
            }
            if let Some(why) = over {
                let bound_at = Instant::now();
                match bind(k) {
                    Ok(new) => {
                        say(format_args!("replaced the session: {why}"));
                        // The old broker is ended only now, so a refused bind leaves it alone.
                        end(broker.take());
                        (held, extended, announce) = (new, bound_at, true);
                        said.clear();
                        (pause, unanswered) = (RETRY, None);
                    }
                    Err(e) => {
                        wait = pause;
                        pause = (pause * 2).min(BIND_PAUSE_MAX);
                        later = Some(format!("{why}; {e}"));
                    }
                }
            }
            if later.is_none() {
                match start(k, &held) {
                    Ok(child) => {
                        broker = Some(child);
                        started = Instant::now();
                        first_start = false;
                    }
                    Err(e) => {
                        // The start waits its turn. The renewal does not wait with it: the pause can be longer than
                        // the session's window leaves.
                        let now = Instant::now();
                        restart_after = now + restart_pause;
                        restart_pause = (restart_pause * 2).min(BIND_PAUSE_MAX);
                        note(&mut said, e);
                        next = restart_after.min(extended + RENEW_EVERY).max(now + RETRY);
                        continue;
                    }
                }
            }
        }
        next = match later {
            Some(why) => {
                note(&mut said, why);
                if extended.elapsed() >= window && broker.is_some() {
                    // Past its window the session serves nothing, so the broker is not left listening.
                    end(broker.take());
                    say("the session's time is over, so the broker is stopped");
                }
                let now = Instant::now();
                let at = now + wait;
                if broker.is_some() {
                    // A long pause still ends the broker when the session's time is over.
                    at.min((extended + window).max(now + RETRY))
                } else {
                    at
                }
            }
            None => (extended + RENEW_EVERY).max(Instant::now() + RETRY),
        };
    }
}
