// recovery.rs — daemon restart: reconcile the journal with the processes.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("State and recovery")
//   - crates/fastenv/docs/service-seam.md ("Runtime contract, version 1")
//   - docs/technical/runtime-architecture/09-security.md (cgroup and PID reuse)
//
// After a restart the journal says which incarnations may own a process. This
// module checks each one against the host and acts only on a process it can
// prove is its own.
//
// Proof of ownership is all of: the same boot ID, a live process at the
// recorded PID with the recorded start time, the recorded cgroup, and a pidfd
// opened and then checked again (the PID could be reused between the check and
// the open). A PID that fails any part is foreign. A foreign PID is never
// signalled, so a reused or unrelated process is left alone.
//
// What it does:
//   - Another boot: nothing is signalled. The old processes died with the host.
//     An activated incarnation is `Exited` with `Exit::Unobserved`.
//   - Same boot, process proven and the incarnation was never activated: it is
//     killed through its pidfd, because nothing records that its barrier may be
//     released. An unmatched prepared process is not adopted.
//   - Same boot, process proven and activated: adopted, with its pidfd. A
//     prepared incarnation with a durable identity stays prepared and pinned.
//   - Activation was in flight (`Activating`): the incarnation is `Uncertain`
//     and its process is pinned and left running. The operator resolves it.
//   - Process gone: the incarnation is `Exited` (`Unobserved`) or `Failed`. Any
//     members left in its daemon-owned cgroup are killed by cgroup, and the
//     incarnation finishes only once the cgroup reads empty. Otherwise it is
//     held `Uncertain` (cleanup-pending) and keeps its charge.
//   - A cgroup under the reserved root that the journal does not know, or that
//     a finished incarnation left running, is killed. A name that is not
//     `inc-<uuid>` is reported and left alone.
//   - Any probe error leaves the incarnation `Uncertain`. Nothing is signalled
//     on a doubt.
//
// A restart decides once. What it leaves live, the server decides again later
// with [`reconcile_incarnation`], so an adopted process that exits, or an
// `Uncertain` one whose cgroup empties, is recorded as ended.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use crate::backend::{ExitView, IncarnationId, Lifecycle};
use crate::containment::SubtreeState;
use crate::journal::{cgroup_name, IncarnationView, Journal, JournalError, ProcessIdentity};

/// What the host says about one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub start_time: u64,
    pub cgroup: String,
}

/// A process held by a pidfd. A signal through it reaches that process only.
pub trait Pin: Send {
    /// What the host says about the pinned process now, or `None` if it exited.
    fn observed(&self) -> io::Result<Option<Observed>>;
    fn kill(&self) -> io::Result<()>;
    /// Send `sig` to the pinned process, and to no other. A `Pin` that can
    /// only end a process refuses anything but `SIGKILL`, so a graceful stop
    /// is never silently turned into a kill, and no signal lands on a PID the
    /// pin does not name.
    fn signal(&self, sig: i32) -> io::Result<()> {
        if sig == libc::SIGKILL {
            self.kill()
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("this pin cannot aim signal {sig}"),
            ))
        }
    }
}

/// The host side of recovery. The Linux implementation reads `/proc`.
pub trait ProcessProbe {
    fn boot_id(&self) -> io::Result<String>;
    /// `None` when no live process has this PID. A zombie is not live.
    fn observe(&self, pid: u32) -> io::Result<Option<Observed>>;
    /// Open a pidfd for the PID. `None` if the process is already gone.
    fn pin(&self, pid: u32) -> io::Result<Option<Box<dyn Pin>>>;
    /// The PIDs in a daemon-owned cgroup, by its `inc-<uuid>` name.
    fn cgroup_pids(&self, name: &str) -> io::Result<Vec<u32>>;
    /// Kill every process in a daemon-owned cgroup, by its name.
    fn kill_cgroup(&self, name: &str) -> io::Result<()>;
    /// Whether a daemon-owned cgroup and everything below it is empty. The
    /// default reads the members alone, for a probe that owns no cgroup
    /// directory.
    fn observe_cgroup(&self, name: &str) -> io::Result<SubtreeState> {
        let members = self.cgroup_pids(name)?.len() as u64;
        Ok(match std::num::NonZeroU64::new(members) {
            Some(processes) => SubtreeState::Live { processes },
            None => SubtreeState::RecursivelyEmpty,
        })
    }
    /// Remove an empty daemon-owned cgroup, by its name. The default does
    /// nothing, for a probe that owns no cgroup directory.
    fn remove_cgroup(&self, _name: &str) -> io::Result<()> {
        Ok(())
    }
    /// The names under the reserved root.
    fn list_reserved(&self) -> io::Result<Vec<String>>;
}

pub struct Adopted {
    pub incarnation: IncarnationId,
    pub pin: Box<dyn Pin>,
}

/// How long cleanup waits for a killed cgroup to empty and be removed. A kill is
/// asynchronous: the kernel ends the members, none instantly, and `cgroup.procs`
/// can stop listing a process while one of its threads is still in the cgroup.
pub const CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How often cleanup looks again while it waits.
const CLEANUP_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Which step of a cleanup failed.
#[derive(Debug)]
pub enum CleanupError {
    /// The kill, or reading whether it landed.
    Kill(io::Error),
    /// The rmdir of the emptied cgroup.
    Remove(io::Error),
}

/// Kill every process in a daemon-owned cgroup, wait, bounded, until its whole
/// subtree is empty, then remove the directory, asking again while the kernel
/// answers busy. The wait and the rmdir share one [`CLEANUP_GRACE`]. `false`
/// means a member outlived the grace and the directory was left: nothing is ever
/// forced out from under a live process.
pub fn kill_and_remove(probe: &dyn ProcessProbe, name: &str) -> Result<bool, CleanupError> {
    let until = std::time::Instant::now() + CLEANUP_GRACE;
    if !kill_and_wait(probe, name, until).map_err(CleanupError::Kill)? {
        return Ok(false);
    }
    loop {
        match probe.remove_cgroup(name) {
            Ok(()) => return Ok(true),
            Err(e)
                if e.raw_os_error() == Some(libc::EBUSY) && std::time::Instant::now() < until =>
            {
                std::thread::sleep(CLEANUP_POLL)
            }
            Err(e) => return Err(CleanupError::Remove(e)),
        }
    }
}

/// Kill every process in a daemon-owned cgroup and wait until `until` for its
/// whole subtree to be empty. The directory stays. `false` means a member
/// outlived the wait.
fn kill_and_wait(
    probe: &dyn ProcessProbe,
    name: &str,
    until: std::time::Instant,
) -> io::Result<bool> {
    probe.kill_cgroup(name)?;
    loop {
        match probe.observe_cgroup(name)? {
            SubtreeState::RecursivelyEmpty => return Ok(true),
            state if std::time::Instant::now() >= until => {
                return match state {
                    SubtreeState::Unknown(why) => Err(io::Error::other(why)),
                    _ => Ok(false),
                }
            }
            _ => std::thread::sleep(CLEANUP_POLL),
        }
    }
}

/// The proof that a daemon-owned cgroup was killed and then read empty. Only
/// [`confirm_cleanup`] and [`confirm_members_gone`] build one: its field is
/// private to this module. [`crate::quota::Ledger::release`] and the daemon's
/// volume detach take it, so capacity and attachments cannot be given back for
/// an incarnation whose cleanup was not confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupProof(());

/// Whether the members of a daemon-owned cgroup are provably gone. Capacity
/// returns only on `Confirmed`. Everything else is `Pending`: the charge stays,
/// the state stays unresolved, and a later sweep retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cleanup {
    /// The kill succeeded and the cgroup was read empty. It carries the proof
    /// a release requires.
    Confirmed(CleanupProof),
    /// Cleanup is not proven. The reason says why.
    Pending(String),
}

impl Cleanup {
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Cleanup::Confirmed(_))
    }

    /// The proof, only on `Confirmed`.
    pub fn proof(&self) -> Option<&CleanupProof> {
        match self {
            Cleanup::Confirmed(p) => Some(p),
            Cleanup::Pending(_) => None,
        }
    }
}

/// The one cleanup every incarnation release goes through. `Confirmed` only
/// when `kill_and_remove` returned `Ok(true)` and a fresh read finds the cgroup
/// empty. A kill or rmdir error, an `Ok(false)` and a kill that left members all
/// come back `Pending`, so no caller can drop the result and free capacity: the
/// ledger release and the volume detach take the [`CleanupProof`] only
/// `Confirmed` carries.
pub fn confirm_cleanup(probe: &dyn ProcessProbe, name: &str) -> Cleanup {
    confirm(probe, name, kill_and_remove(probe, name))
}

/// [`confirm_cleanup`] that keeps the empty cgroup directory, for a job that
/// exited on its own: the directory is what `agent_inventory` reads until
/// `remove`, which confirms again and removes it.
pub fn confirm_members_gone(probe: &dyn ProcessProbe, name: &str) -> Cleanup {
    let until = std::time::Instant::now() + CLEANUP_GRACE;
    let killed = kill_and_wait(probe, name, until).map_err(CleanupError::Kill);
    confirm(probe, name, killed)
}

fn confirm(probe: &dyn ProcessProbe, name: &str, killed: Result<bool, CleanupError>) -> Cleanup {
    match killed {
        Ok(true) => match probe.cgroup_pids(name) {
            Ok(left) if left.is_empty() => Cleanup::Confirmed(CleanupProof(())),
            Ok(left) => Cleanup::Pending(format!(
                "cleanup-pending: {} member(s) remain in {name} after the kill",
                left.len()
            )),
            Err(e) => Cleanup::Pending(format!(
                "cleanup-pending: {name} could not be verified empty: {e}"
            )),
        },
        Ok(false) => Cleanup::Pending(format!(
            "cleanup-pending: a member of {name} outlived the grace"
        )),
        Err(CleanupError::Kill(e)) => {
            Cleanup::Pending(format!("cleanup-pending: {name} could not be killed: {e}"))
        }
        Err(CleanupError::Remove(e)) => {
            Cleanup::Pending(format!("cleanup-pending: {name} could not be removed: {e}"))
        }
    }
}

/// Remove the directory of a cgroup that should already be empty. `true` only
/// when it held no member and the removal succeeded.
pub fn remove_if_empty(probe: &dyn ProcessProbe, name: &str) -> bool {
    matches!(probe.cgroup_pids(name), Ok(p) if p.is_empty()) && probe.remove_cgroup(name).is_ok()
}

#[derive(Default)]
pub struct Report {
    /// Incarnations held `Uncertain` because their cgroup is not proven empty.
    /// Their charge stays. The server's recheck timer, or the next restart, retries.
    pub cleanup_pending: Vec<(IncarnationId, String)>,
    /// `inc-<uuid>` cgroups with no live owner that could not be proven empty.
    /// The ledger inventory must count them as holders.
    pub unresolved_cgroups: Vec<String>,
    /// Proven processes the daemon holds again.
    pub adopted: Vec<Adopted>,
    /// Never-activated processes killed through their pidfd.
    pub killed_unactivated: Vec<IncarnationId>,
    /// Incarnations whose process is gone: `Exited` with `Unobserved`.
    pub exited_unobserved: Vec<IncarnationId>,
    pub failed: Vec<IncarnationId>,
    /// Incarnations left `Uncertain`, with the reason.
    pub uncertain: Vec<(IncarnationId, String)>,
    /// A PID that exists but is not the recorded process. Never signalled.
    pub foreign_pids_untouched: Vec<(IncarnationId, u32)>,
    pub killed_cgroups: Vec<String>,
    /// Names under the reserved root that are not `inc-<uuid>`. Left alone.
    pub unrecognized: Vec<String>,
}

#[derive(Debug)]
pub enum RecoveryError {
    /// The host's boot ID is not the one the journal was opened with.
    BootMismatch {
        journal: String,
        host: String,
    },
    Io(io::Error),
    Journal(JournalError),
}

impl std::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecoveryError::BootMismatch { journal, host } => {
                write!(f, "journal boot {journal} is not host boot {host}")
            }
            RecoveryError::Io(e) => write!(f, "recovery io: {e}"),
            RecoveryError::Journal(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RecoveryError {}

impl From<JournalError> for RecoveryError {
    fn from(e: JournalError) -> Self {
        RecoveryError::Journal(e)
    }
}

impl From<io::Error> for RecoveryError {
    fn from(e: io::Error) -> Self {
        RecoveryError::Io(e)
    }
}

enum Proof {
    /// Same boot, same start time, same cgroup, and a pidfd that holds.
    Proven(Box<dyn Pin>),
    /// The recorded process is not running.
    Gone,
    /// The PID is live and is someone else's.
    Foreign,
}

fn prove(probe: &dyn ProcessProbe, id: &ProcessIdentity) -> io::Result<Proof> {
    let matches = |o: &Observed| o.start_time == id.start_time && o.cgroup == id.cgroup;
    match probe.observe(id.pid)? {
        None => return Ok(Proof::Gone),
        Some(o) if !matches(&o) => return Ok(Proof::Foreign),
        Some(_) => {}
    }
    // The number could be reused between the check above and the pidfd below,
    // so the pinned process is checked again. Only the pidfd names a process.
    let Some(pin) = probe.pin(id.pid)? else {
        return Ok(Proof::Gone);
    };
    match pin.observed()? {
        None => Ok(Proof::Gone),
        Some(o) if matches(&o) => Ok(Proof::Proven(pin)),
        Some(_) => Ok(Proof::Foreign),
    }
}

fn is_activated(l: Lifecycle) -> bool {
    matches!(
        l,
        Lifecycle::Activating | Lifecycle::Running | Lifecycle::Stopping | Lifecycle::Uncertain
    )
}

/// Whether the jobs of the server's launcher outlive the server that launched them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobsAtRestart {
    /// An activated process the next server proves is running is adopted.
    MayRunOn,
    /// Every job ends with its server (`HoldLauncher::jobs_end_with_server`). A process proven at
    /// restart is one that is still exiting: it is killed and finished, never adopted.
    EndWithTheirServer,
}

/// Reconcile every live incarnation and every reserved cgroup, adopting what is proven running. Run it
/// once, after `Journal::open`, before the service accepts a request.
pub fn reconcile(journal: &Journal, probe: &dyn ProcessProbe) -> Result<Report, RecoveryError> {
    reconcile_as(journal, probe, JobsAtRestart::MayRunOn)
}

/// [`reconcile`], for a launcher whose jobs do what `jobs` says when their server ends.
pub fn reconcile_as(
    journal: &Journal,
    probe: &dyn ProcessProbe,
    jobs: JobsAtRestart,
) -> Result<Report, RecoveryError> {
    let host = probe.boot_id()?;
    if host != journal.boot_id() {
        return Err(RecoveryError::BootMismatch {
            journal: journal.boot_id(),
            host,
        });
    }
    let mut report = Report::default();
    for inc in journal.live_incarnations() {
        reconcile_incarnation(journal, probe, jobs, &inc, &mut report)?;
    }
    sweep_cgroups(journal, probe, &mut report)?;
    Ok(report)
}

/// The decision [`reconcile_as`] takes for one live incarnation, added to `report`. The server runs
/// it again, after the restart, on an incarnation the restart left live: a job never reads `Running`
/// once its process is gone, and an `Uncertain` one is finished once its cgroup reads empty (feature
/// `fastenv-job-state-after-server-death`). The server also runs it on an incarnation whose move the journal refused to
/// record, whatever launched it (feature `fastenv-refused-journal-write-marks-job-uncertain`).
pub fn reconcile_incarnation(
    journal: &Journal,
    probe: &dyn ProcessProbe,
    jobs: JobsAtRestart,
    inc: &IncarnationView,
    report: &mut Report,
) -> Result<(), RecoveryError> {
    if let Err(e) = reconcile_one(journal, probe, jobs, inc, report) {
        // A doubt is never resolved by acting. Leave it uncertain.
        let why = format!("recovery could not decide: {e}");
        hold_uncertain(journal, inc, &why, report)?;
    }
    Ok(())
}

fn hold_uncertain(
    journal: &Journal,
    inc: &IncarnationView,
    why: &str,
    report: &mut Report,
) -> Result<(), RecoveryError> {
    if inc.lifecycle != Lifecycle::Uncertain {
        match journal.transition(&inc.id, Lifecycle::Uncertain, None, Some(why.to_owned())) {
            Ok(()) => {}
            // Created cannot go uncertain. It never had a process the daemon knows.
            Err(JournalError::IllegalTransition { .. }) => {
                journal.transition(&inc.id, Lifecycle::Failed, None, Some(why.to_owned()))?;
                report.failed.push(inc.id.clone());
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
    }
    report.uncertain.push((inc.id.clone(), why.to_owned()));
    Ok(())
}

fn finish_gone(
    journal: &Journal,
    probe: &dyn ProcessProbe,
    inc: &IncarnationView,
    note: &str,
    report: &mut Report,
) -> Result<(), RecoveryError> {
    // Members left behind in the daemon-owned cgroup belong to this incarnation.
    let name = cgroup_name(&inc.id);
    if !probe.cgroup_pids(&name)?.is_empty() {
        report.killed_cgroups.push(name.clone());
        if let Cleanup::Pending(why) = confirm_cleanup(probe, &name) {
            // The kill is asynchronous. Until the cgroup reads empty the
            // process may still hold what it was charged, so the incarnation
            // is not finished and its charge is not released.
            report.cleanup_pending.push((inc.id.clone(), why.clone()));
            report.unresolved_cgroups.push(name);
            return hold_uncertain(journal, inc, &why, report);
        }
    }
    if is_activated(inc.lifecycle) {
        journal.transition(
            &inc.id,
            Lifecycle::Exited,
            Some(ExitView::Unobserved),
            Some(note.to_owned()),
        )?;
        report.exited_unobserved.push(inc.id.clone());
    } else {
        journal.transition(&inc.id, Lifecycle::Failed, None, Some(note.to_owned()))?;
        report.failed.push(inc.id.clone());
    }
    Ok(())
}

fn reconcile_one(
    journal: &Journal,
    probe: &dyn ProcessProbe,
    jobs: JobsAtRestart,
    inc: &IncarnationView,
    report: &mut Report,
) -> Result<(), RecoveryError> {
    let Some(identity) = &inc.identity else {
        // No durable identity: no barrier was ever released for it. Whatever sits in
        // its cgroup is unmatched.
        return finish_gone(journal, probe, inc, "no durable process identity", report);
    };
    if identity.boot_id != journal.boot_id() {
        // The host rebooted. The recorded process died with it. Signal nothing.
        let note = "the host rebooted; the old process is gone";
        if is_activated(inc.lifecycle) {
            journal.transition(
                &inc.id,
                Lifecycle::Exited,
                Some(ExitView::Unobserved),
                Some(note.into()),
            )?;
            report.exited_unobserved.push(inc.id.clone());
        } else {
            journal.transition(&inc.id, Lifecycle::Failed, None, Some(note.into()))?;
            report.failed.push(inc.id.clone());
        }
        return Ok(());
    }
    match prove(probe, identity)? {
        Proof::Gone => finish_gone(journal, probe, inc, "the process is gone", report),
        Proof::Foreign => {
            report
                .foreign_pids_untouched
                .push((inc.id.clone(), identity.pid));
            finish_gone(
                journal,
                probe,
                inc,
                "the recorded PID now belongs to another process",
                report,
            )
        }
        Proof::Proven(pin) => match inc.lifecycle {
            Lifecycle::Created | Lifecycle::Preparing => {
                pin.kill()?;
                journal.transition(
                    &inc.id,
                    Lifecycle::Failed,
                    None,
                    Some("unmatched prepared process killed at restart".into()),
                )?;
                report.killed_unactivated.push(inc.id.clone());
                report.failed.push(inc.id.clone());
                Ok(())
            }
            // The kill of a dead server's job is asynchronous, so its process can still be here. Adopting
            // it would leave an incarnation that reads running, with no image pin and nothing that ever
            // records its end. A cgroup that does not empty in the grace holds it uncertain.
            _ if jobs == JobsAtRestart::EndWithTheirServer => {
                pin.kill()?;
                finish_gone(journal, probe, inc, "the job ended with its server", report)
            }
            Lifecycle::Activating => {
                journal.transition(
                    &inc.id,
                    Lifecycle::Uncertain,
                    None,
                    Some("activation was in flight at restart".into()),
                )?;
                report
                    .uncertain
                    .push((inc.id.clone(), "activation was in flight".into()));
                report.adopted.push(Adopted {
                    incarnation: inc.id.clone(),
                    pin,
                });
                Ok(())
            }
            _ => {
                report.adopted.push(Adopted {
                    incarnation: inc.id.clone(),
                    pin,
                });
                Ok(())
            }
        },
    }
}

fn sweep_cgroups(
    journal: &Journal,
    probe: &dyn ProcessProbe,
    report: &mut Report,
) -> Result<(), RecoveryError> {
    let known = journal.all_incarnations();
    for name in probe.list_reserved()? {
        let Some(uuid) = name.strip_prefix("inc-") else {
            report.unrecognized.push(name);
            continue;
        };
        let Ok(id) = IncarnationId::parse(uuid) else {
            report.unrecognized.push(name);
            continue;
        };
        let owner = known.iter().find(|i| i.id == id);
        // A live incarnation was decided above. Anything else with members is a leak.
        let leaked = match owner {
            Some(i) => !matches!(
                journal.incarnation(&i.id).map(|v| v.lifecycle),
                Some(l) if matches!(
                    l,
                    Lifecycle::Prepared
                        | Lifecycle::Activating
                        | Lifecycle::Running
                        | Lifecycle::Stopping
                        | Lifecycle::Uncertain
                )
            ),
            None => true,
        };
        if leaked && !probe.cgroup_pids(&name)?.is_empty() && !report.killed_cgroups.contains(&name)
        {
            report.killed_cgroups.push(name.clone());
            if !confirm_cleanup(probe, &name).is_confirmed() {
                report.unresolved_cgroups.push(name);
            }
        }
    }
    Ok(())
}

// ---- Linux -----------------------------------------------------------------

/// Read `/proc/<pid>/stat` and `/proc/<pid>/cgroup`.
pub fn observe_proc(proc_root: &Path, pid: u32) -> io::Result<Option<Observed>> {
    let stat = match std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) {
        Ok(s) => s,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ESRCH)) => {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };
    // The command name may hold spaces and parentheses. The last ')' ends it.
    let after = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat has no command name"))?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    // fields[0] is field 3 (state). start time is field 22.
    let state = fields.first().copied().unwrap_or("");
    if state == "Z" || state == "X" {
        return Ok(None);
    }
    let start_time = fields
        .get(19)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat has no start time"))?;
    let cg = match std::fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")) {
        Ok(s) => s,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ESRCH)) => {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };
    let cgroup = cg
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no cgroup v2 line"))?
        .to_owned();
    Ok(Some(Observed { start_time, cgroup }))
}

/// The members of a cgroup directory, read from its `cgroup.procs`. `None` when the directory is gone.
/// The process inventory of `recovery-process-mount-pin-and-credential-inventories` reads an
/// incarnation's cgroup with it: an exited or removed incarnation must have no member left.
pub fn cgroup_members(dir: &Path) -> io::Result<Option<Vec<u32>>> {
    match std::fs::read_to_string(dir.join("cgroup.procs")) {
        Ok(s) => Ok(Some(
            s.split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok())
                .collect(),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The lines of a `mountinfo` text whose mount root, mount point or source names `needle`. The mount
/// inventory reads the host's own mount table with it: no mount of an incarnation may appear there.
pub fn mounts_naming(mountinfo: &str, needle: &str) -> Vec<String> {
    if needle.is_empty() {
        return Vec::new();
    }
    mountinfo
        .lines()
        .filter(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // Field 4 is the mount root, field 5 the mount point; the source follows the " - " separator.
            let source = l
                .split_once(" - ")
                .map(|(_, rest)| rest.split_whitespace().nth(1).unwrap_or(""))
                .unwrap_or("");
            [
                f.get(3).copied().unwrap_or(""),
                f.get(4).copied().unwrap_or(""),
                source,
            ]
            .iter()
            .any(|x| x.contains(needle))
        })
        .map(str::to_owned)
        .collect()
}

pub struct LinuxPin {
    fd: OwnedFd,
    pid: u32,
    proc_root: PathBuf,
}

impl Pin for LinuxPin {
    fn observed(&self) -> io::Result<Option<Observed>> {
        // A readable pidfd means the process has exited.
        let mut p = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, zero timeout.
        let rc = unsafe { libc::poll(&mut p, 1, 0) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc > 0 {
            return Ok(None);
        }
        observe_proc(&self.proc_root, self.pid)
    }

    fn kill(&self) -> io::Result<()> {
        self.signal(libc::SIGKILL)
    }

    fn signal(&self, sig: i32) -> io::Result<()> {
        // SAFETY: the pidfd is owned by this value; no siginfo, no flags.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // The process already ended; the pidfd cannot signal anything else.
        if e.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(e)
        }
    }
}

/// The host probe: `/proc`, pidfds, and a daemon-owned cgroup subtree.
pub struct LinuxProbe {
    proc_root: PathBuf,
    cgroup_fs: PathBuf,
    /// The reserved root, relative to the cgroup filesystem.
    reserved_root: String,
}

impl LinuxProbe {
    pub fn new(cgroup_fs: &Path, reserved_root: &str) -> LinuxProbe {
        LinuxProbe {
            proc_root: PathBuf::from("/proc"),
            cgroup_fs: cgroup_fs.to_path_buf(),
            reserved_root: reserved_root.trim_matches('/').to_owned(),
        }
    }

    fn dir_of(&self, name: &str) -> io::Result<PathBuf> {
        // Only a plain `inc-<uuid>` child of the reserved root is ever touched.
        let ok = name
            .strip_prefix("inc-")
            .is_some_and(|u| IncarnationId::parse(u).is_ok());
        if !ok {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a daemon-owned cgroup name",
            ));
        }
        Ok(self.cgroup_fs.join(&self.reserved_root).join(name))
    }
}

impl ProcessProbe for LinuxProbe {
    fn boot_id(&self) -> io::Result<String> {
        Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned())
    }

    fn observe(&self, pid: u32) -> io::Result<Option<Observed>> {
        observe_proc(&self.proc_root, pid)
    }

    fn pin(&self, pid: u32) -> io::Result<Option<Box<dyn Pin>>> {
        // SAFETY: pidfd_open takes a PID and flags and returns a new descriptor or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 {
            let e = io::Error::last_os_error();
            // ESRCH: no such process. EINVAL: the number is live but is not a process (a thread that is
            // not its group's leader holds it), which is what a recorded pid becomes once the kernel
            // reuses it as a thread id. The flags are zero and the pid is positive, so EINVAL cannot
            // mean a bad argument here. Neither is the recorded process, so neither is ever signalled.
            return if matches!(e.raw_os_error(), Some(libc::ESRCH | libc::EINVAL)) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        // SAFETY: the syscall returned a fresh descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        Ok(Some(Box::new(LinuxPin {
            fd,
            pid,
            proc_root: self.proc_root.clone(),
        })))
    }

    fn cgroup_pids(&self, name: &str) -> io::Result<Vec<u32>> {
        match std::fs::read_to_string(self.dir_of(name)?.join("cgroup.procs")) {
            Ok(s) => Ok(s.lines().filter_map(|l| l.trim().parse().ok()).collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e),
        }
    }

    fn kill_cgroup(&self, name: &str) -> io::Result<()> {
        use std::io::Write;
        // A cgroup that does not exist holds no member, so there is nothing
        // to kill: a second cleanup of a removed cgroup is confirmed, not
        // pending forever.
        let mut f = match File::options()
            .write(true)
            .open(self.dir_of(name)?.join("cgroup.kill"))
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        f.write_all(b"1")
    }

    fn observe_cgroup(&self, name: &str) -> io::Result<SubtreeState> {
        Ok(crate::ns::nest::cgroups::observe_subtree(
            &self.dir_of(name)?,
        ))
    }

    fn remove_cgroup(&self, name: &str) -> io::Result<()> {
        // A cgroup directory holds only kernel interface files, so an empty one
        // is removed with rmdir. A cgroup with members refuses, which is the
        // safe direction: nothing is forced out from under a live process.
        match std::fs::remove_dir(self.dir_of(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn list_reserved(&self) -> io::Result<Vec<String>> {
        let dir = self.cgroup_fs.join(&self.reserved_root);
        match std::fs::read_dir(dir) {
            Ok(it) => Ok(it
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::time::Instant;

    use super::*;
    use crate::ns::nest::cgroups::observe_subtree;

    const CGROUP_FS: &str = "/sys/fs/cgroup";
    const INC: &str = "inc-00000000-0000-4000-8000-00000000f5c5";
    /// How many times a stop looks at the cgroup (a read of it, or an rmdir) before the test ends
    /// the member it holds there.
    const LOOKS_BEFORE_THE_END: u32 = 5;

    /// A [`LinuxProbe`] that records every rmdir a stop makes, with what the subtree held at that
    /// moment, and ends the held member only after the stop has looked [`LOOKS_BEFORE_THE_END`]
    /// times.
    struct Watched {
        inner: LinuxProbe,
        end_member: Box<dyn Fn()>,
        rmdir: fn(&LinuxProbe, &str) -> io::Result<()>,
        looks: Cell<u32>,
        rmdirs: RefCell<Vec<(SubtreeState, Option<String>)>>,
    }

    impl Watched {
        fn look(&self) {
            self.looks.set(self.looks.get() + 1);
            if self.looks.get() == LOOKS_BEFORE_THE_END {
                (self.end_member)();
            }
        }
    }

    impl ProcessProbe for Watched {
        fn boot_id(&self) -> io::Result<String> {
            self.inner.boot_id()
        }
        fn observe(&self, pid: u32) -> io::Result<Option<Observed>> {
            self.inner.observe(pid)
        }
        fn pin(&self, pid: u32) -> io::Result<Option<Box<dyn Pin>>> {
            self.inner.pin(pid)
        }
        fn cgroup_pids(&self, name: &str) -> io::Result<Vec<u32>> {
            self.look();
            self.inner.cgroup_pids(name)
        }
        fn kill_cgroup(&self, name: &str) -> io::Result<()> {
            self.inner.kill_cgroup(name)
        }
        fn observe_cgroup(&self, name: &str) -> io::Result<SubtreeState> {
            self.look();
            self.inner.observe_cgroup(name)
        }
        fn remove_cgroup(&self, name: &str) -> io::Result<()> {
            let held = observe_subtree(&self.inner.dir_of(name)?);
            let done = (self.rmdir)(&self.inner, name);
            let refused = done.as_ref().err().map(ToString::to_string);
            self.rmdirs.borrow_mut().push((held, refused));
            self.look();
            done
        }
        fn list_reserved(&self) -> io::Result<Vec<String>> {
            self.inner.list_reserved()
        }
    }

    /// Stop the incarnation, and check that the stop waited for the held member and made its one
    /// rmdir only once the subtree was empty.
    fn assert_the_stop_waits(
        inner: LinuxProbe,
        rmdir: fn(&LinuxProbe, &str) -> io::Result<()>,
        end_member: Box<dyn Fn()>,
    ) {
        let probe = Watched {
            inner,
            end_member,
            rmdir,
            looks: Cell::new(0),
            rmdirs: RefCell::default(),
        };
        let verdict = confirm_cleanup(&probe, INC);
        let rmdirs = probe.rmdirs.borrow();
        assert!(
            rmdirs
                .iter()
                .all(|(held, _)| *held == SubtreeState::RecursivelyEmpty),
            "an rmdir ran before the subtree was empty: {rmdirs:?}; the stop answered {verdict:?}"
        );
        assert!(verdict.is_confirmed(), "{verdict:?}");
        assert_eq!(*rmdirs, [(SubtreeState::RecursivelyEmpty, None)]);
        assert!(probe.looks.get() >= LOOKS_BEFORE_THE_END);
        assert!(!probe.inner.dir_of(INC).unwrap().exists());
    }

    /// A cgroup directory this test made. Removed when dropped.
    struct Made(PathBuf);

    impl Made {
        fn new(dir: PathBuf) -> Made {
            std::fs::create_dir(&dir).unwrap_or_else(|e| panic!("mkdir {}: {e}", dir.display()));
            Made(dir)
        }
    }

    impl Drop for Made {
        fn drop(&mut self) {
            let until = Instant::now() + CLEANUP_GRACE;
            while std::fs::remove_dir(&self.0).is_err() && self.0.exists() && Instant::now() < until
            {
                std::thread::sleep(CLEANUP_POLL);
            }
        }
    }

    /// A live process whose first thread has exited: a second thread runs on. Killed and reaped
    /// when dropped.
    struct FirstThreadExited(libc::pid_t);

    /// The second thread of [`FirstThreadExited`]. It sleeps until it is killed.
    extern "C" fn sleep_until_killed(_: *mut libc::c_void) -> libc::c_int {
        // SAFETY: raw system calls with no pointer arguments: die with the test thread that forked
        // this process, then ppoll on no descriptor with no timeout.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            loop {
                libc::syscall(libc::SYS_ppoll, 0usize, 0usize, 0usize, 0usize, 8usize);
            }
        }
    }

    impl FirstThreadExited {
        fn start() -> FirstThreadExited {
            let mut stack = vec![0u128; 4096];
            // SAFETY: the forked child of this threaded process only makes system calls: it
            // clones one thread onto its own copy of `stack`, then ends its first thread alone
            // (`SYS_exit`, not `exit_group`).
            let pid = unsafe {
                let pid = libc::fork();
                if pid == 0 {
                    let flags = libc::CLONE_VM | libc::CLONE_SIGHAND | libc::CLONE_THREAD;
                    let top = stack.as_mut_ptr().add(stack.len()).cast();
                    if libc::clone(sleep_until_killed, top, flags, std::ptr::null_mut()) < 0 {
                        libc::_exit(1);
                    }
                    libc::syscall(libc::SYS_exit, 0);
                }
                pid
            };
            assert!(pid > 0, "fork: {}", io::Error::last_os_error());
            let child = FirstThreadExited(pid);
            let until = Instant::now() + std::time::Duration::from_secs(10);
            // `/proc/<pid>/stat` is the first thread's: `Z` once it has exited.
            while !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z')))
            {
                assert!(Instant::now() < until, "the first thread did not exit");
                std::thread::sleep(CLEANUP_POLL);
            }
            child
        }
    }

    impl Drop for FirstThreadExited {
        fn drop(&mut self) {
            // SAFETY: the PID is this value's own unreaped child.
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
                libc::waitpid(self.0, std::ptr::null_mut(), 0);
            }
        }
    }

    /// The real kernel. A thread that `cgroup.procs` does not list keeps the incarnation's cgroup
    /// populated, as a killed multi-threaded job does while it exits. Moving the process in after
    /// its first thread exited holds that state still.
    #[test]
    fn a_stop_waits_for_a_thread_cgroup_procs_does_not_list() {
        let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let delegated = crate::run_cgroup::delegation_root(&mine, Path::new(CGROUP_FS));
        crate::not_run_without!(
            delegated.is_some(),
            "a cgroup v2 subtree delegated to this uid (a process under user@UID.service)"
        );
        let reserved = Made::new(
            delegated
                .unwrap()
                .join(format!("fscs-recovery-test-{}", std::process::id())),
        );
        let incarnation = Made::new(reserved.0.join(INC));
        // Declared last, so it is dropped first: the cgroups empty before they are removed.
        let member = FirstThreadExited::start();
        let pid = member.0;
        std::fs::write(incarnation.0.join("cgroup.procs"), pid.to_string()).unwrap();

        let read = |file: &str| std::fs::read_to_string(incarnation.0.join(file)).unwrap();
        assert_eq!(read("cgroup.procs"), "", "no process is listed");
        assert!(read("cgroup.events").starts_with("populated 1\n"));
        let threads = read("cgroup.threads");
        assert_eq!(threads.lines().count(), 1, "{threads:?}");
        assert_ne!(threads.trim(), pid.to_string(), "the second thread");
        let early = std::fs::remove_dir(&incarnation.0).unwrap_err();
        assert_eq!(early.raw_os_error(), Some(libc::EBUSY), "{early}");

        let root = reserved.0.strip_prefix(CGROUP_FS).unwrap();
        assert_the_stop_waits(
            LinuxProbe::new(Path::new(CGROUP_FS), root.to_str().unwrap()),
            |probe, name| probe.remove_cgroup(name),
            // `cgroup.kill` does not reach a process whose first thread is outside the cgroup, so
            // the test ends it.
            Box::new(move || {
                // SAFETY: the PID is the test's own unreaped child.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            }),
        );
    }

    /// The same state on plain files, for a host that delegates no cgroup. The rmdir is the
    /// kernel's answer as the real test observes it: busy while the group reads populated.
    #[test]
    fn a_stop_waits_while_a_populated_cgroup_lists_no_process() {
        let fs = tempfile::tempdir().unwrap();
        let dir = fs.path().join("reserved").join(INC);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cgroup.procs"), "").unwrap();
        std::fs::write(dir.join("cgroup.kill"), "").unwrap();
        let events = dir.join("cgroup.events");
        std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
        assert_the_stop_waits(
            LinuxProbe::new(fs.path(), "reserved"),
            |probe, name| {
                let dir = probe.dir_of(name)?;
                if std::fs::read_to_string(dir.join("cgroup.events"))?.starts_with("populated 1") {
                    return Err(io::Error::from_raw_os_error(libc::EBUSY));
                }
                std::fs::remove_dir_all(dir)
            },
            Box::new(move || std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap()),
        );
    }

    /// A cgroup that reads empty and answers busy to its first `busy` rmdirs.
    struct BusyRmdir {
        busy: u32,
        asked: Cell<u32>,
    }

    impl ProcessProbe for BusyRmdir {
        fn boot_id(&self) -> io::Result<String> {
            Ok(String::new())
        }
        fn observe(&self, _pid: u32) -> io::Result<Option<Observed>> {
            Ok(None)
        }
        fn pin(&self, _pid: u32) -> io::Result<Option<Box<dyn Pin>>> {
            Ok(None)
        }
        fn cgroup_pids(&self, _name: &str) -> io::Result<Vec<u32>> {
            Ok(Vec::new())
        }
        fn kill_cgroup(&self, _name: &str) -> io::Result<()> {
            Ok(())
        }
        fn remove_cgroup(&self, _name: &str) -> io::Result<()> {
            self.asked.set(self.asked.get() + 1);
            if self.asked.get() > self.busy {
                return Ok(());
            }
            Err(io::Error::from_raw_os_error(libc::EBUSY))
        }
        fn list_reserved(&self) -> io::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn an_rmdir_answered_busy_is_asked_again_within_the_grace() {
        let probe = BusyRmdir {
            busy: 3,
            asked: Cell::new(0),
        };
        assert!(confirm_cleanup(&probe, INC).is_confirmed());
        assert_eq!(probe.asked.get(), 4);
    }

    #[test]
    fn an_rmdir_still_busy_after_the_grace_is_reported_as_could_not_be_removed() {
        let probe = BusyRmdir {
            busy: u32::MAX,
            asked: Cell::new(0),
        };
        let started = Instant::now();
        let verdict = confirm_cleanup(&probe, INC);
        assert!(started.elapsed() >= CLEANUP_GRACE);
        assert!(probe.asked.get() > 1, "the rmdir was asked again");
        let busy = io::Error::from_raw_os_error(libc::EBUSY);
        assert_eq!(
            verdict,
            Cleanup::Pending(format!(
                "cleanup-pending: {INC} could not be removed: {busy}"
            ))
        );
    }
}
