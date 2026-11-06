// watchdog.rs — the independent domain watchdog: bounded timed-job supervision
// that does not die with the request-serving daemon.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/03-architecture.md ("Service lifetime")
//   - docs/technical/runtime-architecture/04-fastenv-service.md (deadline enrollment)
//   - docs/technical/runtime-architecture/11-testing.md ("Fault matrix")
//   - crates/fastenv/docs/service-seam.md ("The independent domain watchdog, as implemented")
//
// One watchdog per trust domain, in its own operating-system process, under the
// same ordinary uid as the daemon. It holds no socket and accepts no command:
// its whole input is the durable enrollment records the daemon writes under
// `<state>/watchdog`, each naming one incarnation, its deadline, its daemon-owned
// cgroup and the pinned process identity the journal recorded. Nothing else is
// read, so there is no channel through which a caller could ask it to end
// something it was not admitted to end.
//
// Rules this file keeps:
//   - Enforcement is the watchdog's alone. The daemon admits, enrolls and
//     reconciles; it runs no deadline timer of its own, because a timer in the
//     request-serving process is exactly what a crash disables.
//   - A deadline is durable before the job can activate. The daemon writes the
//     enrollment and fsyncs it; the watchdog writes its acknowledgment, naming
//     its own epoch, and fsyncs that. `wire_server` releases a timed job's
//     barrier only against an acknowledgment at the live watchdog's epoch.
//   - One watchdog per domain: the directory is held by an exclusive `flock`, so
//     a second one refuses rather than supervising the same deadlines twice.
//     Each generation takes a fresh, monotonically greater epoch, so an
//     acknowledgment from a dead generation never passes for a live one.
//   - A process is only ever signalled through a pidfd whose re-observed start
//     time and cgroup equal the enrolled ones. Anything else is left alone and
//     only the daemon-owned cgroup is killed, by name.
//   - An enrollment recorded under another boot ID is never signalled: the host
//     rebooted and that process died with it.
//   - No outcome this module can produce means "the deadline was met". A
//     deadline with no live watchdog reads `Unavailable`, and records that
//     cannot be read read `Unknown`.
//
// Not implemented, and not claimed: renewal. A deadline is absolute from the
// moment it is enrolled; there is no lease the daemon refreshes and no
// missed-renewal kill. Who starts it: `fastenv watchdog --wire-config FILE`
// for the domain `fastenv serve --wire-config FILE` serves
// (`wire_serve::open_watchdog_on_host`), and a throwaway server starts and holds
// its own (`crate::throwaway`). Both are in service-seam.md, "Starting the
// domain watchdog".

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::backend::IncarnationId;
use crate::journal::{cgroup_name, Clock, ProcessIdentity};
use crate::recovery::{observe_proc, ProcessProbe};

/// The watchdog's directory under a daemon's state root.
pub const DIR: &str = "watchdog";

/// Where a watchdog and a daemon read the host's process table. The watchdog is
/// a host process of the control plane, not a contained job, so only its start
/// time and liveness are read here and never its cgroup.
const PROC: &str = "/proc";

/// How long `Supervisor::open` waits for the domain lock a forked child may
/// still hold a copy of. A live watchdog holds it for good.
const LOCK_GRACE: Duration = Duration::from_millis(500);

/// The longest a single enforcement spends waiting out a kill grace, whatever
/// the enrollment asked for. A tick never blocks past it.
const MAX_GRACE: Duration = Duration::from_secs(60);

// ---- the records ------------------------------------------------------------

/// What the daemon asks the watchdog to hold. `incarnation` and `process` are
/// the journal's own, never a second copy of the same facts.
#[derive(Debug, Clone)]
pub struct DeadlineIntent {
    pub incarnation: IncarnationId,
    pub process: ProcessIdentity,
    pub deadline_unix_ms: NonZeroU64,
    pub kill_grace_ms: NonZeroU64,
}

/// The pinned identity of the watchdog process itself. It is a host process of
/// the control plane, not a contained job, so it has no cgroup of its own here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogIdentity {
    pub boot_id: String,
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`: clock ticks after boot.
    pub start_time: u64,
}

/// The one watchdog of a domain, as it last wrote itself down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// Monotonic per watchdog generation. An acknowledgment names the epoch
    /// that wrote it, so a dead generation's acknowledgment is never live.
    pub epoch: u64,
    pub identity: WatchdogIdentity,
    pub heartbeat_unix_ms: u64,
}

/// One admitted deadline, as it is durable on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrollment {
    pub incarnation: IncarnationId,
    /// The identity the journal recorded for the held process.
    pub process: ProcessIdentity,
    /// The daemon-owned cgroup of the incarnation, `inc-<incarnation>`.
    pub cgroup: String,
    pub deadline_unix_ms: u64,
    pub kill_grace_ms: u64,
    pub enrolled_unix_ms: u64,
}

/// The watchdog's durable acknowledgment of one enrollment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub incarnation: IncarnationId,
    pub epoch: u64,
    pub acknowledged_unix_ms: u64,
}

/// What became of one deadline. None of these means the deadline was met.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// The watchdog ended the job at its deadline. `pinned` is true when the
    /// exact enrolled process was the one signalled through its pidfd; false
    /// when only members of the daemon-owned cgroup were ended.
    Enforced {
        killed_at_unix_ms: u64,
        pinned: bool,
    },
    /// The deadline passed and there was nothing of the job left to end. Not an
    /// enforcement, and not a met deadline.
    Vanished { at_unix_ms: u64 },
    /// The enrollment names another boot. The recorded process died with the
    /// host, so nothing was signalled.
    HostRebooted { at_unix_ms: u64 },
}

/// A terminal record of one deadline, written before the enrollment is dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub incarnation: IncarnationId,
    pub epoch: u64,
    #[serde(flatten)]
    pub verdict: Verdict,
}

/// What the daemon sees of one incarnation's deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogObservation {
    /// No deadline is enrolled for this incarnation.
    NotEnrolled,
    /// Enrolled, with no acknowledgment from the live watchdog yet. A timed job
    /// stays behind its barrier.
    Enrolled,
    /// Enrolled and durably acknowledged by the watchdog that is live now.
    Acknowledged { epoch: u64 },
    /// The watchdog ended the job at its deadline.
    Enforced {
        killed_at_unix_ms: NonZeroU64,
        pinned: bool,
    },
    /// The deadline passed with nothing left to end.
    Vanished { at_unix_ms: NonZeroU64 },
    /// No live watchdog holds this deadline. Nothing is enforcing it, and
    /// nothing claims it was met.
    Unavailable { reason: String },
    /// The records cannot be read, so the outcome cannot be established.
    Unknown(String),
}

/// Every deadline a domain has admitted, and every enrollment record that
/// cannot be read. One unreadable record never hides the rest: an unknown
/// deadline is reported by name, not by silence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Enrolled {
    pub deadlines: Vec<Enrollment>,
    /// `(record, why)` for each enrollment that is present and unreadable.
    pub unreadable: Vec<(String, String)>,
}

/// Whether a domain has a live watchdog, and if not, why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supervision {
    /// A holder record whose process is proven and whose heartbeat is fresh.
    Live { epoch: u64, pid: u32 },
    /// The holder process is proven and its heartbeat is older than the bound.
    Stale { epoch: u64, pid: u32, age_ms: u64 },
    /// The holder record names a process that is not running, or is another one.
    Gone { epoch: u64, pid: u32 },
    /// The holder record names another boot.
    OtherBoot { epoch: u64, boot_id: String },
    /// No watchdog has ever held this domain.
    Absent,
    /// The holder record cannot be read or parsed.
    Unknown(String),
}

impl Supervision {
    /// The epoch of the live watchdog, or `None` when there is none.
    pub fn live_epoch(&self) -> Option<u64> {
        match self {
            Supervision::Live { epoch, .. } => Some(*epoch),
            _ => None,
        }
    }

    /// Why no watchdog is live, as a short reason for a refusal or a record.
    pub fn reason(&self) -> String {
        match self {
            Supervision::Live { epoch, pid } => {
                format!("a watchdog is live at epoch {epoch} (pid {pid})")
            }
            Supervision::Stale { epoch, pid, age_ms } => format!(
                "the domain watchdog at epoch {epoch} (pid {pid}) last reported {age_ms} ms ago"
            ),
            Supervision::Gone { epoch, pid } => {
                format!("the domain watchdog at epoch {epoch} (pid {pid}) is gone")
            }
            Supervision::OtherBoot { epoch, boot_id } => format!(
                "the domain watchdog at epoch {epoch} belongs to boot {boot_id}, not this one"
            ),
            Supervision::Absent => "no watchdog has ever held this domain".to_owned(),
            Supervision::Unknown(e) => format!("the watchdog holder record cannot be read: {e}"),
        }
    }
}

// ---- errors -----------------------------------------------------------------

#[derive(Debug)]
pub enum WatchdogError {
    /// Another watchdog holds this domain.
    Locked(PathBuf),
    Io(io::Error),
    /// A record is present and is not what it claims to be.
    Record {
        path: PathBuf,
        reason: String,
    },
    /// No acknowledgment at the live epoch arrived inside the bound.
    NotAcknowledged {
        incarnation: IncarnationId,
        epoch: u64,
        waited_ms: u64,
    },
    /// There is no live watchdog to enroll with.
    NoSupervision(String),
    /// The kill did not prove the cgroup empty. No verdict is written and the
    /// enrollment stays, so the next pass retries. A job is never reported
    /// terminated while a member may still run.
    CleanupPending {
        cgroup: String,
        reason: String,
    },
}

impl std::fmt::Display for WatchdogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WatchdogError::Locked(p) => {
                write!(f, "another watchdog already holds {}", p.display())
            }
            WatchdogError::Io(e) => write!(f, "watchdog io: {e}"),
            WatchdogError::CleanupPending { cgroup, reason } => {
                write!(f, "cleanup of {cgroup} is not proven: {reason}")
            }
            WatchdogError::Record { path, reason } => {
                write!(f, "{} is not a watchdog record: {reason}", path.display())
            }
            WatchdogError::NotAcknowledged {
                incarnation,
                epoch,
                waited_ms,
            } => write!(
                f,
                "the deadline of {incarnation} was not acknowledged at epoch {epoch} within {waited_ms} ms"
            ),
            WatchdogError::NoSupervision(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for WatchdogError {}

impl From<io::Error> for WatchdogError {
    fn from(e: io::Error) -> WatchdogError {
        WatchdogError::Io(e)
    }
}

// ---- the seam ---------------------------------------------------------------

/// The daemon side of the watchdog: enroll a deadline, read what the watchdog
/// made of it. [`Enroller`] implements it.
pub trait IndependentWatchdog {
    type DeadlineAck;
    type Error;
    fn enroll(&self, intent: &DeadlineIntent) -> Result<Self::DeadlineAck, Self::Error>;
    fn observe(&self, incarnation: &IncarnationId) -> Result<WatchdogObservation, Self::Error>;
}

// ---- durable record storage -------------------------------------------------

fn dir_0700(p: &Path) -> io::Result<()> {
    std::fs::create_dir_all(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
}

fn sync_dir(p: &Path) -> io::Result<()> {
    File::open(p).and_then(|d| d.sync_all())
}

/// Write `v` to `path`, fsynced, and make it visible by one rename. A reader
/// sees the whole record or no record.
fn write_record<T: Serialize>(path: &Path, v: &T) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(v).map_err(io::Error::other)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Read one record. `Ok(None)` is an absent record; a present record that does
/// not parse is an error, never silently absent.
fn read_record<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, WatchdogError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok(Some(v)),
        Err(e) => Err(WatchdogError::Record {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }),
    }
}

fn remove_record(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                let _ = sync_dir(parent);
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The three record directories and the holder file of one domain.
#[derive(Debug, Clone)]
struct Layout {
    dir: PathBuf,
}

impl Layout {
    fn make(dir: &Path) -> io::Result<Layout> {
        dir_0700(dir)?;
        for sub in ["enroll", "ack", "outcome"] {
            dir_0700(&dir.join(sub))?;
        }
        Ok(Layout {
            dir: dir.to_path_buf(),
        })
    }

    fn holder(&self) -> PathBuf {
        self.dir.join("holder.json")
    }
    fn enroll(&self, inc: &IncarnationId) -> PathBuf {
        self.dir.join("enroll").join(format!("{inc}.json"))
    }
    fn ack(&self, inc: &IncarnationId) -> PathBuf {
        self.dir.join("ack").join(format!("{inc}.json"))
    }
    fn outcome(&self, inc: &IncarnationId) -> PathBuf {
        self.dir.join("outcome").join(format!("{inc}.json"))
    }

    /// Every enrollment on disk, by incarnation order, and every record that
    /// cannot be read. A file name that is not `<uuid>.json` is not a record of
    /// this layout and is skipped.
    fn enrollments(&self) -> Enrolled {
        let mut out = Enrolled::default();
        let read = match std::fs::read_dir(self.dir.join("enroll")) {
            Ok(it) => it,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return out,
            // The directory itself is unreadable, so no deadline can be seen.
            // That is reported, never read as "none enrolled".
            Err(e) => {
                out.unreadable.push(("enroll".to_owned(), e.to_string()));
                return out;
            }
        };
        let mut names: Vec<String> = read
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            let Ok(inc) = IncarnationId::parse(stem) else {
                continue;
            };
            match read_record::<Enrollment>(&self.enroll(&inc)) {
                // The record must be the one this file name names, or the
                // directory and the record disagree and nothing acts on it.
                Ok(Some(e)) if e.incarnation != inc => out.unreadable.push((
                    name,
                    format!("it names {} and the file names {inc}", e.incarnation),
                )),
                Ok(Some(e)) => out.deadlines.push(e),
                Ok(None) => {}
                Err(e) => out.unreadable.push((name, e.to_string())),
            }
        }
        out
    }
}

/// Whether the holder record is a watchdog that is live now.
fn supervision_of(
    layout: &Layout,
    boot_id: &str,
    now_ms: u64,
    stale_after: Duration,
) -> Supervision {
    let holder = match read_record::<Holder>(&layout.holder()) {
        Ok(Some(h)) => h,
        Ok(None) => return Supervision::Absent,
        Err(e) => return Supervision::Unknown(e.to_string()),
    };
    if holder.identity.boot_id != boot_id {
        return Supervision::OtherBoot {
            epoch: holder.epoch,
            boot_id: holder.identity.boot_id,
        };
    }
    match observe_proc(Path::new(PROC), holder.identity.pid) {
        Ok(Some(o)) if o.start_time == holder.identity.start_time => {}
        Ok(_) => {
            return Supervision::Gone {
                epoch: holder.epoch,
                pid: holder.identity.pid,
            }
        }
        Err(e) => return Supervision::Unknown(e.to_string()),
    }
    let age = now_ms.saturating_sub(holder.heartbeat_unix_ms);
    if age > stale_after.as_millis() as u64 {
        return Supervision::Stale {
            epoch: holder.epoch,
            pid: holder.identity.pid,
            age_ms: age,
        };
    }
    Supervision::Live {
        epoch: holder.epoch,
        pid: holder.identity.pid,
    }
}

/// This process's own pinned identity, for the holder record.
fn own_identity(boot_id: &str) -> io::Result<WatchdogIdentity> {
    // SAFETY: getpid cannot fail.
    let pid = unsafe { libc::getpid() } as u32;
    let seen = observe_proc(Path::new(PROC), pid)?
        .ok_or_else(|| io::Error::other("this process cannot observe itself"))?;
    Ok(WatchdogIdentity {
        boot_id: boot_id.to_owned(),
        pid,
        start_time: seen.start_time,
    })
}

// ---- the daemon side --------------------------------------------------------

/// The request-serving daemon's handle on the domain watchdog. It writes
/// enrollments and reads acknowledgments and outcomes; it enforces nothing.
pub struct Enroller {
    layout: Layout,
    boot_id: String,
    clock: Arc<dyn Clock>,
    stale_after: Duration,
}

impl Enroller {
    /// Open the domain's watchdog directory, creating it if the watchdog has
    /// not run yet. It takes no lock: the daemon is not the watchdog.
    pub fn open(
        dir: &Path,
        boot_id: &str,
        clock: Arc<dyn Clock>,
        stale_after: Duration,
    ) -> Result<Enroller, WatchdogError> {
        Ok(Enroller {
            layout: Layout::make(dir)?,
            boot_id: boot_id.to_owned(),
            clock,
            stale_after,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.layout.dir
    }

    /// Whether this domain has a live watchdog right now.
    pub fn supervision(&self) -> Supervision {
        supervision_of(
            &self.layout,
            &self.boot_id,
            self.clock.now_ms(),
            self.stale_after,
        )
    }

    /// Make one deadline durable. The record is fsynced before this returns, so
    /// a daemon that dies next leaves the deadline behind it, not with it.
    /// Enrolling the same incarnation twice with the same deadline is the same
    /// record; a different deadline for a live enrollment is refused, because a
    /// deadline is not moved once a job was admitted under it.
    pub fn enroll_durably(&self, intent: &DeadlineIntent) -> Result<(), WatchdogError> {
        let path = self.layout.enroll(&intent.incarnation);
        let record = Enrollment {
            incarnation: intent.incarnation.clone(),
            process: intent.process.clone(),
            cgroup: cgroup_name(&intent.incarnation),
            deadline_unix_ms: intent.deadline_unix_ms.get(),
            kill_grace_ms: intent.kill_grace_ms.get(),
            enrolled_unix_ms: self.clock.now_ms(),
        };
        if let Some(existing) = read_record::<Enrollment>(&path)? {
            let same = existing.process == record.process
                && existing.deadline_unix_ms == record.deadline_unix_ms
                && existing.cgroup == record.cgroup;
            return if same {
                Ok(())
            } else {
                Err(WatchdogError::Record {
                    path,
                    reason: format!(
                        "{} is already enrolled to a deadline of {} ms and a deadline is never moved",
                        existing.incarnation, existing.deadline_unix_ms
                    ),
                })
            };
        }
        write_record(&path, &record)?;
        Ok(())
    }

    pub fn enrollment(&self, inc: &IncarnationId) -> Result<Option<Enrollment>, WatchdogError> {
        read_record(&self.layout.enroll(inc))
    }

    /// Every deadline this domain has admitted and not released, with every
    /// record that cannot be read named beside them.
    pub fn enrolled(&self) -> Enrolled {
        self.layout.enrollments()
    }

    pub fn acknowledgment(&self, inc: &IncarnationId) -> Result<Option<Ack>, WatchdogError> {
        read_record(&self.layout.ack(inc))
    }

    pub fn outcome(&self, inc: &IncarnationId) -> Result<Option<Outcome>, WatchdogError> {
        read_record(&self.layout.outcome(inc))
    }

    /// Wait, bounded, for an acknowledgment from the watchdog at `epoch`. An
    /// acknowledgment from any other epoch does not count: it came from a
    /// generation that is no longer holding this domain.
    pub fn await_acknowledgment(
        &self,
        inc: &IncarnationId,
        epoch: u64,
        limit: Duration,
    ) -> Result<Ack, WatchdogError> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(a) = self.acknowledgment(inc)? {
                if a.epoch == epoch {
                    return Ok(a);
                }
            }
            if Instant::now() >= deadline {
                return Err(WatchdogError::NotAcknowledged {
                    incarnation: inc.clone(),
                    epoch,
                    waited_ms: limit.as_millis() as u64,
                });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Drop a deadline the daemon has finished with: the job is stopped, removed
    /// or terminated. The acknowledgment goes first, so a watchdog that reads
    /// between the two removals finds an enrollment it has not acknowledged at
    /// its epoch and does not enforce it. Any terminal outcome record stays.
    pub fn release(&self, inc: &IncarnationId) -> Result<(), WatchdogError> {
        remove_record(&self.layout.ack(inc))?;
        remove_record(&self.layout.enroll(inc))?;
        Ok(())
    }

    /// What the daemon can say about one incarnation's deadline. No arm of this
    /// reports a met deadline: an unsupervised one is `Unavailable` and an
    /// unreadable one is `Unknown`.
    pub fn observation(&self, inc: &IncarnationId) -> WatchdogObservation {
        match self.outcome(inc) {
            Ok(Some(o)) => return observation_of(&o.verdict),
            Ok(None) => {}
            Err(e) => return WatchdogObservation::Unknown(e.to_string()),
        }
        match self.enrollment(inc) {
            Ok(None) => return WatchdogObservation::NotEnrolled,
            Err(e) => return WatchdogObservation::Unknown(e.to_string()),
            Ok(Some(_)) => {}
        }
        let supervision = self.supervision();
        let Some(epoch) = supervision.live_epoch() else {
            return WatchdogObservation::Unavailable {
                reason: supervision.reason(),
            };
        };
        match self.acknowledgment(inc) {
            Ok(Some(a)) if a.epoch == epoch => WatchdogObservation::Acknowledged { epoch },
            Ok(_) => WatchdogObservation::Enrolled,
            Err(e) => WatchdogObservation::Unknown(e.to_string()),
        }
    }
}

fn observation_of(v: &Verdict) -> WatchdogObservation {
    match v {
        Verdict::Enforced {
            killed_at_unix_ms,
            pinned,
        } => match NonZeroU64::new(*killed_at_unix_ms) {
            Some(at) => WatchdogObservation::Enforced {
                killed_at_unix_ms: at,
                pinned: *pinned,
            },
            // A zero clock reading cannot time an enforcement, so the outcome
            // is not established rather than asserted.
            None => WatchdogObservation::Unknown(
                "the enforcement record carries no time of death".to_owned(),
            ),
        },
        Verdict::Vanished { at_unix_ms } => match NonZeroU64::new(*at_unix_ms) {
            Some(at) => WatchdogObservation::Vanished { at_unix_ms: at },
            None => WatchdogObservation::Unknown(
                "the deadline record carries no time of passing".to_owned(),
            ),
        },
        Verdict::HostRebooted { .. } => WatchdogObservation::Unavailable {
            reason: "the enrollment belongs to another boot; its process died with the host"
                .to_owned(),
        },
    }
}

impl IndependentWatchdog for Enroller {
    type DeadlineAck = Ack;
    type Error = WatchdogError;

    /// Enroll durably and return the live watchdog's acknowledgment. A domain
    /// with no live watchdog is refused before anything is written: a deadline
    /// nobody holds is never admitted.
    fn enroll(&self, intent: &DeadlineIntent) -> Result<Ack, WatchdogError> {
        let supervision = self.supervision();
        let Some(epoch) = supervision.live_epoch() else {
            return Err(WatchdogError::NoSupervision(supervision.reason()));
        };
        self.enroll_durably(intent)?;
        self.await_acknowledgment(&intent.incarnation, epoch, self.stale_after)
    }

    fn observe(&self, incarnation: &IncarnationId) -> Result<WatchdogObservation, WatchdogError> {
        Ok(self.observation(incarnation))
    }
}

// ---- the watchdog process ---------------------------------------------------

/// How a watchdog paces itself, and the one test hook it has.
#[derive(Debug, Clone)]
pub struct Settings {
    /// How long `run` sleeps between passes. Each pass writes the heartbeat,
    /// so it also sets how fresh the daemon's liveness reading is.
    pub tick: Duration,
    /// A test hook: acknowledge nothing, so a daemon's timed job is never
    /// activated. `run` never sets it; only a test that builds a [`Supervisor`]
    /// does, and it names the boundary it is proving.
    pub pause_acknowledgment: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            tick: Duration::from_millis(50),
            pause_acknowledgment: false,
        }
    }
}

/// What one pass of the watchdog did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pass {
    pub acknowledged: Vec<IncarnationId>,
    pub enforced: Vec<(IncarnationId, Verdict)>,
    /// Enrollments whose records could not be acted on, with the reason. The
    /// watchdog keeps running: one bad record does not stop the others.
    pub undecided: Vec<(String, String)>,
}

/// The independent watchdog of one domain. Holds the directory's exclusive
/// lock for as long as it lives.
pub struct Supervisor {
    layout: Layout,
    _lock: File,
    epoch: u64,
    identity: WatchdogIdentity,
    probe: Box<dyn ProcessProbe + Send + Sync>,
    clock: Arc<dyn Clock>,
    settings: Settings,
}

impl Supervisor {
    /// Take the domain, as the one watchdog of it: lock the directory, take the
    /// next epoch, pin this process's own identity and write the first
    /// heartbeat. A second watchdog on the same directory is refused.
    pub fn open(
        dir: &Path,
        boot_id: &str,
        probe: Box<dyn ProcessProbe + Send + Sync>,
        clock: Arc<dyn Clock>,
        settings: Settings,
    ) -> Result<Supervisor, WatchdogError> {
        let layout = Layout::make(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(layout.dir.join("LOCK"))?;
        // A child forked by this process holds a copy of the lock until it
        // execs. A short grace rides out that window; a live watchdog holds it
        // for good, so it is still refused.
        let started = Instant::now();
        loop {
            // SAFETY: flock on a descriptor this function owns.
            let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            if started.elapsed() > LOCK_GRACE {
                return Err(WatchdogError::Locked(layout.dir.clone()));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // The epoch is monotonic across generations, so an acknowledgment one
        // generation wrote can never pass for the live one's.
        let previous = read_record::<Holder>(&layout.holder())?;
        let epoch = previous.map(|h| h.epoch).unwrap_or(0) + 1;
        let identity = own_identity(boot_id)?;
        let me = Supervisor {
            layout,
            _lock: lock,
            epoch,
            identity,
            probe,
            clock,
            settings,
        };
        me.heartbeat()?;
        Ok(me)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn dir(&self) -> &Path {
        &self.layout.dir
    }

    /// Say that this watchdog is still here, with its pinned identity, so the
    /// daemon can tell a live watchdog from a dead one.
    pub fn heartbeat(&self) -> Result<(), WatchdogError> {
        write_record(
            &self.layout.holder(),
            &Holder {
                epoch: self.epoch,
                identity: self.identity.clone(),
                heartbeat_unix_ms: self.clock.now_ms(),
            },
        )?;
        Ok(())
    }

    /// One pass: report liveness, acknowledge every enrollment this generation
    /// has not acknowledged, then enforce every deadline that has passed.
    pub fn pass(&self) -> Result<Pass, WatchdogError> {
        self.heartbeat()?;
        let mut out = Pass::default();
        let enrolled = self.layout.enrollments();
        // A record that cannot be read is reported and the rest are still
        // decided: one bad record never stops the watchdog from enforcing every
        // other deadline it holds.
        out.undecided = enrolled.unreadable;
        for enrollment in enrolled.deadlines {
            if let Err(e) = self.decide(&enrollment, &mut out) {
                out.undecided
                    .push((enrollment.incarnation.to_string(), e.to_string()));
            }
        }
        Ok(out)
    }

    /// Acknowledge or enforce one enrollment.
    fn decide(&self, e: &Enrollment, out: &mut Pass) -> Result<(), WatchdogError> {
        let now = self.clock.now_ms();
        // An enrollment from another boot names a process that died with the
        // host. Nothing is signalled, and the deadline is retired by name.
        if e.process.boot_id != self.identity.boot_id {
            self.finish(e, Verdict::HostRebooted { at_unix_ms: now })?;
            out.enforced.push((
                e.incarnation.clone(),
                Verdict::HostRebooted { at_unix_ms: now },
            ));
            return Ok(());
        }
        let acked = matches!(
            read_record::<Ack>(&self.layout.ack(&e.incarnation))?,
            Some(a) if a.epoch == self.epoch
        );
        if !acked {
            if self.settings.pause_acknowledgment {
                return Ok(());
            }
            write_record(
                &self.layout.ack(&e.incarnation),
                &Ack {
                    incarnation: e.incarnation.clone(),
                    epoch: self.epoch,
                    acknowledged_unix_ms: now,
                },
            )?;
            out.acknowledged.push(e.incarnation.clone());
        }
        if now < e.deadline_unix_ms {
            return Ok(());
        }
        let verdict = self.enforce(e)?;
        self.finish(e, verdict.clone())?;
        out.enforced.push((e.incarnation.clone(), verdict));
        Ok(())
    }

    /// End the job of one passed deadline. The pinned process is signalled
    /// through a pidfd whose re-observed start time and cgroup equal the
    /// enrolled ones, and nothing else ever is; whatever the entrypoint left
    /// behind is killed by cgroup, by name.
    fn enforce(&self, e: &Enrollment) -> Result<Verdict, WatchdogError> {
        let matches = |o: &crate::recovery::Observed| {
            o.start_time == e.process.start_time && o.cgroup == e.process.cgroup
        };
        let pin = match self.probe.observe(e.process.pid)? {
            Some(o) if matches(&o) => {
                // The number could be reused between the check and the open, so
                // the pinned process is checked again. Only the pidfd names it.
                match self.probe.pin(e.process.pid)? {
                    Some(p) => match p.observed()? {
                        Some(o) if matches(&o) => Some(p),
                        _ => None,
                    },
                    None => None,
                }
            }
            _ => None,
        };
        let members_before = self.probe.cgroup_pids(&e.cgroup)?;
        let mut pinned = false;
        if let Some(p) = pin {
            let grace = Duration::from_millis(e.kill_grace_ms).min(MAX_GRACE);
            if !grace.is_zero() && p.signal(libc::SIGTERM).is_ok() {
                let until = Instant::now() + grace;
                while Instant::now() < until {
                    if matches!(p.observed(), Ok(None)) {
                        break;
                    }
                    // The heartbeat keeps going while a grace is waited out, so
                    // waiting for a job to exit is never read as a dead watchdog.
                    let _ = self.heartbeat();
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            pinned = p.kill().is_ok() || matches!(p.observed(), Ok(None));
        }
        // Members of the daemon-owned cgroup go whether the pin held or not: the
        // cgroup is named, so this reaches no process outside it. The removal
        // waits, bounded, for the kill to take effect; a member that outlives
        // the grace is not reported terminated: the enrollment stays and the
        // next pass retries it.
        if let crate::recovery::Cleanup::Pending(reason) =
            crate::recovery::confirm_cleanup(self.probe.as_ref(), &e.cgroup)
        {
            return Err(WatchdogError::CleanupPending {
                cgroup: e.cgroup.clone(),
                reason,
            });
        }
        let at = self.clock.now_ms();
        Ok(if pinned || !members_before.is_empty() {
            Verdict::Enforced {
                killed_at_unix_ms: at,
                pinned,
            }
        } else {
            Verdict::Vanished { at_unix_ms: at }
        })
    }

    /// Record the terminal verdict, fsynced, then drop the enrollment and its
    /// acknowledgment. The outcome is durable before the deadline stops being,
    /// so a watchdog that dies here leaves a record and not a silence.
    fn finish(&self, e: &Enrollment, verdict: Verdict) -> Result<(), WatchdogError> {
        write_record(
            &self.layout.outcome(&e.incarnation),
            &Outcome {
                incarnation: e.incarnation.clone(),
                epoch: self.epoch,
                verdict,
            },
        )?;
        remove_record(&self.layout.ack(&e.incarnation))?;
        remove_record(&self.layout.enroll(&e.incarnation))?;
        // An empty cgroup directory of a retired deadline is removed. One with a
        // member refuses, which is the safe direction: nothing is forced out
        // from under a live process, and no signal is sent from here. The
        // reboot path reaches this without ever killing anything.
        let _ = self.probe.remove_cgroup(&e.cgroup);
        Ok(())
    }

    /// Supervise until the process is ended. A pass that fails is logged and
    /// the next one is taken: a watchdog that stops looking is worse than one
    /// that could not decide a single record.
    pub fn run(&self) -> ! {
        loop {
            self.run_while(|| true);
        }
    }

    /// As [`Supervisor::run`], until `keep` says to stop. `keep` is read before
    /// every pass. A throwaway server's watchdog stops when the process that
    /// started it is gone (`crate::throwaway`); an operator's never does.
    pub fn run_while(&self, keep: impl Fn() -> bool) {
        while keep() {
            match self.pass() {
                Ok(p) => {
                    for (inc, why) in &p.undecided {
                        tracing::warn!(incarnation = %inc, reason = %why, "watchdog could not decide a deadline");
                    }
                    for (inc, verdict) in &p.enforced {
                        tracing::info!(incarnation = %inc, verdict = ?verdict, "watchdog retired a deadline");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "a watchdog pass failed"),
            }
            std::thread::sleep(self.settings.tick);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::{Observed, Pin};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct Manual(Mutex<u64>);
    impl Clock for Manual {
        fn now_ms(&self) -> u64 {
            *self.0.lock().unwrap()
        }
    }
    impl Manual {
        fn set(&self, ms: u64) {
            *self.0.lock().unwrap() = ms;
        }
    }

    /// A host whose process table a test writes. Every signal is recorded, not
    /// sent: this suite proves the watchdog's decisions, never a real kill.
    /// `tests/runtime_watchdog.rs` is where real processes die.
    #[derive(Default)]
    struct Host {
        boot: String,
        procs: Mutex<BTreeMap<u32, Observed>>,
        cgroups: Mutex<BTreeMap<String, Vec<u32>>>,
        acted: Mutex<Vec<String>>,
    }

    /// A handle on the fake host, so the probe and its pins share one table.
    #[derive(Clone)]
    struct FakeHost(Arc<Host>);

    impl FakeHost {
        /// A host with one job process, placed in the incarnation's cgroup.
        fn with(boot: &str, inc: &IncarnationId, pid: u32) -> FakeHost {
            let id = identity(boot, pid, inc);
            let host = Host {
                boot: boot.to_owned(),
                ..Host::default()
            };
            host.procs.lock().unwrap().insert(
                pid,
                Observed {
                    start_time: id.start_time,
                    cgroup: id.cgroup.clone(),
                },
            );
            host.cgroups
                .lock()
                .unwrap()
                .insert(cgroup_name(inc), vec![pid]);
            FakeHost(Arc::new(host))
        }

        fn alive(&self, pid: u32) -> bool {
            self.0.procs.lock().unwrap().contains_key(&pid)
        }

        fn becomes(&self, pid: u32, start_time: u64, cgroup: &str) {
            self.0.procs.lock().unwrap().insert(
                pid,
                Observed {
                    start_time,
                    cgroup: cgroup.to_owned(),
                },
            );
        }

        fn empty_cgroup(&self, name: &str) {
            self.0
                .cgroups
                .lock()
                .unwrap()
                .insert(name.to_owned(), vec![]);
        }

        fn acted(&self) -> Vec<String> {
            self.0.acted.lock().unwrap().clone()
        }
    }

    struct FakePin {
        pid: u32,
        host: Arc<Host>,
    }

    impl Pin for FakePin {
        fn observed(&self) -> io::Result<Option<Observed>> {
            Ok(self.host.procs.lock().unwrap().get(&self.pid).cloned())
        }
        fn kill(&self) -> io::Result<()> {
            self.host
                .acted
                .lock()
                .unwrap()
                .push(format!("kill {}", self.pid));
            self.host.procs.lock().unwrap().remove(&self.pid);
            Ok(())
        }
        fn signal(&self, sig: i32) -> io::Result<()> {
            self.host
                .acted
                .lock()
                .unwrap()
                .push(format!("signal {sig} {}", self.pid));
            Ok(())
        }
    }

    impl ProcessProbe for FakeHost {
        fn boot_id(&self) -> io::Result<String> {
            Ok(self.0.boot.clone())
        }
        fn observe(&self, pid: u32) -> io::Result<Option<Observed>> {
            Ok(self.0.procs.lock().unwrap().get(&pid).cloned())
        }
        fn pin(&self, pid: u32) -> io::Result<Option<Box<dyn Pin>>> {
            if !self.alive(pid) {
                return Ok(None);
            }
            Ok(Some(Box::new(FakePin {
                pid,
                host: Arc::clone(&self.0),
            })))
        }
        fn cgroup_pids(&self, name: &str) -> io::Result<Vec<u32>> {
            let procs = self.0.procs.lock().unwrap();
            Ok(self
                .0
                .cgroups
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| procs.contains_key(p))
                .collect())
        }
        fn kill_cgroup(&self, name: &str) -> io::Result<()> {
            self.0.acted.lock().unwrap().push(format!("cgroup {name}"));
            let members = self.cgroup_pids(name)?;
            let mut procs = self.0.procs.lock().unwrap();
            for p in members {
                procs.remove(&p);
            }
            Ok(())
        }
        fn list_reserved(&self) -> io::Result<Vec<String>> {
            Ok(self.0.cgroups.lock().unwrap().keys().cloned().collect())
        }
    }

    fn inc(n: u8) -> IncarnationId {
        IncarnationId::parse(&format!("00000000-0000-4000-8000-0000000000{n:02x}")).unwrap()
    }

    fn identity(boot: &str, pid: u32, inc: &IncarnationId) -> ProcessIdentity {
        ProcessIdentity {
            boot_id: boot.to_owned(),
            pid,
            start_time: 1000 + pid as u64,
            cgroup: format!("/domain/{}", cgroup_name(inc)),
        }
    }

    fn intent(id: &ProcessIdentity, inc: &IncarnationId, deadline: u64) -> DeadlineIntent {
        DeadlineIntent {
            incarnation: inc.clone(),
            process: id.clone(),
            deadline_unix_ms: NonZeroU64::new(deadline).unwrap(),
            kill_grace_ms: NonZeroU64::new(1).unwrap(),
        }
    }

    fn watchdog(dir: &Path, boot: &str, host: &FakeHost, clock: &Arc<Manual>) -> Supervisor {
        Supervisor::open(
            dir,
            boot,
            Box::new(host.clone()),
            Arc::clone(clock) as Arc<dyn Clock>,
            Settings::default(),
        )
        .unwrap()
    }

    fn enroller(dir: &Path, boot: &str, clock: &Arc<Manual>) -> Enroller {
        Enroller::open(
            dir,
            boot,
            Arc::clone(clock) as Arc<dyn Clock>,
            Duration::from_secs(5),
        )
        .unwrap()
    }

    #[test]
    fn a_passed_deadline_ends_the_pinned_process_and_leaves_a_terminal_record() {
        let dir = tempfile::tempdir().unwrap();
        let boot = "boot-a";
        let one = inc(1);
        let host = FakeHost::with(boot, &one, 4242);
        let clock = Arc::new(Manual(Mutex::new(1_000)));
        let w = watchdog(dir.path(), boot, &host, &clock);
        let e = enroller(dir.path(), boot, &clock);
        let id = identity(boot, 4242, &one);
        e.enroll_durably(&intent(&id, &one, 2_000)).unwrap();

        // Before the deadline: acknowledged at this watchdog's epoch, and
        // nothing is ended.
        let p = w.pass().unwrap();
        assert_eq!(p.acknowledged, vec![one.clone()]);
        assert!(p.enforced.is_empty());
        assert_eq!(
            e.acknowledgment(&one).unwrap().unwrap().epoch,
            w.epoch(),
            "the acknowledgment names the watchdog generation that wrote it"
        );
        assert!(host.alive(4242));

        // Past the deadline: the pinned process is ended, and so is its cgroup.
        clock.set(2_001);
        let p = w.pass().unwrap();
        assert_eq!(
            p.enforced,
            vec![(
                one.clone(),
                Verdict::Enforced {
                    killed_at_unix_ms: 2_001,
                    pinned: true
                }
            )]
        );
        assert!(!host.alive(4242));
        let acted = host.acted();
        assert!(acted.contains(&"kill 4242".to_owned()), "{acted:?}");
        assert!(
            acted.contains(&format!("cgroup {}", cgroup_name(&one))),
            "{acted:?}"
        );
        // The enrollment is retired, and the record of what happened stays.
        assert!(e.enrollment(&one).unwrap().is_none());
        assert!(e.acknowledgment(&one).unwrap().is_none());
        assert!(matches!(
            e.observation(&one),
            WatchdogObservation::Enforced { pinned: true, .. }
        ));
    }

    #[test]
    fn a_pid_that_is_no_longer_the_enrolled_process_is_never_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let boot = "boot-b";
        let one = inc(2);
        let host = FakeHost::with(boot, &one, 77);
        let clock = Arc::new(Manual(Mutex::new(1_000)));
        let w = watchdog(dir.path(), boot, &host, &clock);
        let e = enroller(dir.path(), boot, &clock);
        let id = identity(boot, 77, &one);
        e.enroll_durably(&intent(&id, &one, 2_000)).unwrap();
        w.pass().unwrap();

        // The PID now names another process, in no cgroup of this domain.
        // Nothing of it may be signalled.
        host.becomes(77, 999_999, "/elsewhere");
        host.empty_cgroup(&cgroup_name(&one));
        clock.set(2_001);
        let p = w.pass().unwrap();
        assert_eq!(
            p.enforced,
            vec![(one.clone(), Verdict::Vanished { at_unix_ms: 2_001 })],
            "a deadline with nothing of its own left to end is not an enforcement"
        );
        assert!(host.alive(77), "the reused PID is untouched");
        let acted = host.acted();
        assert!(!acted.iter().any(|k| k.contains("77")), "{acted:?}");
        assert!(matches!(
            e.observation(&one),
            WatchdogObservation::Vanished { .. }
        ));
    }

    #[test]
    fn an_enrollment_from_another_boot_is_retired_without_a_signal() {
        let dir = tempfile::tempdir().unwrap();
        let one = inc(3);
        // The host is on `boot-now`; the enrollment was written on `boot-old`.
        let host = FakeHost::with("boot-now", &one, 31);
        let clock = Arc::new(Manual(Mutex::new(5_000)));
        let w = watchdog(dir.path(), "boot-now", &host, &clock);
        let e = enroller(dir.path(), "boot-now", &clock);
        let old = identity("boot-old", 31, &one);
        e.enroll_durably(&intent(&old, &one, 9_000)).unwrap();
        let p = w.pass().unwrap();
        assert_eq!(
            p.enforced,
            vec![(one.clone(), Verdict::HostRebooted { at_unix_ms: 5_000 })]
        );
        assert!(p.acknowledged.is_empty());
        assert!(host.acted().is_empty(), "nothing is signalled");
        // A reboot is an availability fact, never a met deadline.
        assert!(matches!(
            e.observation(&one),
            WatchdogObservation::Unavailable { .. }
        ));
    }

    #[test]
    fn a_second_watchdog_on_one_domain_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let one = inc(4);
        let host = FakeHost::with("boot-c", &one, 12);
        let clock = Arc::new(Manual(Mutex::new(1)));
        let first = watchdog(dir.path(), "boot-c", &host, &clock);
        let second = Supervisor::open(
            dir.path(),
            "boot-c",
            Box::new(host.clone()),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Settings::default(),
        );
        assert!(
            matches!(second, Err(WatchdogError::Locked(_))),
            "a domain has one watchdog"
        );
        assert_eq!(first.epoch(), 1);
        drop(first);
        // The next generation takes a greater epoch, so no acknowledgment of
        // the previous one passes for it.
        assert_eq!(watchdog(dir.path(), "boot-c", &host, &clock).epoch(), 2);
    }

    #[test]
    fn an_acknowledgment_of_a_dead_generation_is_not_an_acknowledgment() {
        let dir = tempfile::tempdir().unwrap();
        let one = inc(5);
        let host = FakeHost::with("boot-d", &one, 55);
        let clock = Arc::new(Manual(Mutex::new(1_000)));
        let e = enroller(dir.path(), "boot-d", &clock);
        let id = identity("boot-d", 55, &one);
        {
            let first = watchdog(dir.path(), "boot-d", &host, &clock);
            e.enroll_durably(&intent(&id, &one, 9_000)).unwrap();
            first.pass().unwrap();
            assert_eq!(
                e.observation(&one),
                WatchdogObservation::Acknowledged { epoch: 1 }
            );
        }
        // That generation is gone and a new one holds the domain. Until it
        // acknowledges, the deadline is enrolled and not acknowledged, so a
        // timed job of it cannot be activated.
        let second = Supervisor::open(
            dir.path(),
            "boot-d",
            Box::new(host.clone()),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Settings {
                pause_acknowledgment: true,
                ..Settings::default()
            },
        )
        .unwrap();
        assert_eq!(e.acknowledgment(&one).unwrap().unwrap().epoch, 1);
        second.pass().unwrap();
        assert_eq!(e.observation(&one), WatchdogObservation::Enrolled);
        let waited = e
            .await_acknowledgment(&one, 2, Duration::from_millis(20))
            .expect_err("nothing acknowledged it at epoch 2");
        assert!(
            waited
                .to_string()
                .contains("was not acknowledged at epoch 2"),
            "{waited}"
        );
    }

    #[test]
    fn a_deadline_with_no_live_watchdog_is_unavailable_and_never_met() {
        let dir = tempfile::tempdir().unwrap();
        let one = inc(6);
        let host = FakeHost::with("boot-e", &one, 66);
        let clock = Arc::new(Manual(Mutex::new(1_000)));
        let e = enroller(dir.path(), "boot-e", &clock);
        let id = identity("boot-e", 66, &one);

        // No watchdog has ever held this domain: enrolling is refused outright.
        assert_eq!(e.supervision(), Supervision::Absent);
        let refused = IndependentWatchdog::enroll(&e, &intent(&id, &one, 2_000));
        assert!(matches!(refused, Err(WatchdogError::NoSupervision(_))));
        assert!(
            e.enrollment(&one).unwrap().is_none(),
            "a deadline nobody holds is never written"
        );

        // One did hold it, and its heartbeat is now old. The deadline is
        // enrolled, unsupervised, and reported as unavailable.
        {
            let w = watchdog(dir.path(), "boot-e", &host, &clock);
            e.enroll_durably(&intent(&id, &one, 2_000)).unwrap();
            w.pass().unwrap();
        }
        clock.set(1_000_000);
        assert!(matches!(e.supervision(), Supervision::Stale { .. }));
        match e.observation(&one) {
            WatchdogObservation::Unavailable { reason } => {
                assert!(reason.contains("last reported"), "{reason}")
            }
            other => panic!("expected unavailable, got {other:?}"),
        }
    }

    #[test]
    fn a_deadline_is_durable_and_is_never_moved_once_it_is_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let one = inc(7);
        let clock = Arc::new(Manual(Mutex::new(1_000)));
        let e = enroller(dir.path(), "boot-f", &clock);
        let id = identity("boot-f", 7, &one);
        e.enroll_durably(&intent(&id, &one, 2_000)).unwrap();
        // The same deadline again is the same record.
        e.enroll_durably(&intent(&id, &one, 2_000)).unwrap();
        let moved = e.enroll_durably(&intent(&id, &one, 9_000));
        assert!(matches!(moved, Err(WatchdogError::Record { .. })));
        assert_eq!(e.enrollment(&one).unwrap().unwrap().deadline_unix_ms, 2_000);
        assert_eq!(e.enrolled().deadlines.len(), 1);

        // A fresh reader of the same directory sees the record: it is on disk,
        // not in the process that wrote it.
        let other = enroller(dir.path(), "boot-f", &clock);
        assert_eq!(other.enrolled().deadlines.len(), 1);
        other.release(&one).unwrap();
        assert!(e.enrolled().deadlines.is_empty());
        assert_eq!(e.observation(&one), WatchdogObservation::NotEnrolled);
    }

    #[test]
    fn an_unreadable_record_is_unknown_and_never_hides_the_deadline_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let (torn, good) = (inc(8), inc(9));
        let host = FakeHost::with("boot-g", &good, 91);
        let clock = Arc::new(Manual(Mutex::new(1_000)));
        let w = watchdog(dir.path(), "boot-g", &host, &clock);
        let e = enroller(dir.path(), "boot-g", &clock);
        std::fs::write(dir.path().join("enroll").join(format!("{torn}.json")), b"{").unwrap();
        e.enroll_durably(&intent(&identity("boot-g", 91, &good), &good, 2_000))
            .unwrap();

        // The unreadable one is named, never read as a deadline and never read
        // as an outcome.
        let enrolled = e.enrolled();
        assert_eq!(enrolled.deadlines.len(), 1, "{enrolled:?}");
        assert_eq!(enrolled.unreadable.len(), 1, "{enrolled:?}");
        assert!(matches!(
            e.observation(&torn),
            WatchdogObservation::Unknown(_)
        ));

        // And the deadline beside it is still acknowledged and still enforced:
        // one bad record does not blind the watchdog to the rest.
        let p = w.pass().unwrap();
        assert_eq!(p.acknowledged, vec![good.clone()]);
        assert_eq!(p.undecided.len(), 1, "{p:?}");
        clock.set(2_001);
        let p = w.pass().unwrap();
        assert_eq!(
            p.enforced,
            vec![(
                good.clone(),
                Verdict::Enforced {
                    killed_at_unix_ms: 2_001,
                    pinned: true
                }
            )]
        );
        assert!(!host.alive(91));
    }
}
