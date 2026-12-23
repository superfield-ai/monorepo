//! `melt deploy stop` on the native provider: end every process the deployment of one spec started.
//!
//! Canonical: `melt/docs/design/deploy.md`, "Stopping a deployment". Feature
//! `melt-deploy-stop-ends-every-native-workload`.
//!
//! The order is the reverse of how the processes depend on each other. The scheduler goes first, while the API
//! service its replicas drain through still runs. Then every job and service of the spec, in the reverse of the run
//! order. Then the `pg_rotation` brokers those services dialed. Every stop names an exact incarnation, and the
//! report says by name whatever could not be proven stopped. A scheduler that has not exited at the end of the wait
//! still drains through those processes, so the stop then ends none of them.

use std::collections::BTreeSet;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, DeploymentId, IncarnationId, Lifecycle, Scope, ServiceId, SessionId,
};
use fastenv::journal::SystemClock;
use fastenv::reservations::{ControllerIdentity, DurableRecord, Liveness, Replica};
use melt_runtime::native::{Deployer, Options};
use melt_runtime::scheduler_launcher::service_for;

use super::{
    backup_worker_left, connect, read_backup_worker_left, scale_config, session_id, stop_request,
    wire_configs, write_backup_worker_left,
};
use crate::deploy::{Report, Spec, Step};
use crate::scheduler_wiring::{
    open_authority, read_scheduler_left, replica_stop_bound, write_scheduler_left, LeftReplica,
    ProviderRecord, SeenIncarnations, SCHEDULER_LEFT,
};

/// The lock each `melt deploy scheduler` process of a deployment holds, shared, for as long as it runs.
pub(crate) const SCHEDULER_LOCK: &str = "scheduler.lock";
/// The lock each `melt deploy backup-worker` process of a deployment holds, shared, for as long as it runs.
pub(crate) const BACKUP_WORKER_LOCK: &str = "backup-worker.lock";

/// How long a backup worker may take to exit once its tool job is stopped.
const BACKUP_WORKER_BOUND: Duration = Duration::from_secs(60);
/// What `melt deploy stop` allows past the scheduler's own bound before it reports the process as still running.
const SCHEDULER_MARGIN: Duration = Duration::from_secs(30);
/// How long past its stop grace a provider stop may take to report the process gone.
const STOP_MARGIN_SECS: u64 = 30;

fn open_lock(spec: &Spec, name: &str) -> Result<fs::File, String> {
    let path = stop_request(spec).with_file_name(name);
    let fail = |e: std::io::Error| format!("cannot open the lock {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(fail)
}

/// `flock` on `f`. `Ok(false)` when `LOCK_NB` was asked and another holder conflicts.
fn flock(f: &fs::File, how: libc::c_int) -> Result<bool, String> {
    loop {
        // SAFETY: flock on a descriptor the caller owns.
        if unsafe { libc::flock(f.as_raw_fd(), how) } == 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            std::io::ErrorKind::Interrupted => {}
            std::io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(format!("cannot lock: {e}")),
        }
    }
}

/// Mark this process as a running `name` of the deployment until the file is dropped. It waits while a
/// `melt deploy stop` holds the lock. The descriptor is close-on-exec, so no child inherits it.
pub(crate) fn running(spec: &Spec, name: &str) -> Result<fs::File, String> {
    let f = open_lock(spec, name)?;
    flock(&f, libc::LOCK_SH)?;
    Ok(f)
}

/// Wait up to `bound` until no process holds `name`. The returned file keeps a new one from starting while the
/// caller holds it. `None` when a holder remains at the bound.
fn wait_gone(spec: &Spec, name: &str, bound: Duration) -> Result<Option<fs::File>, String> {
    let f = open_lock(spec, name)?;
    let until = Instant::now() + bound;
    loop {
        if flock(&f, libc::LOCK_EX | libc::LOCK_NB)? {
            return Ok(Some(f));
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the process of one incarnation is gone from this host, whichever principal started it. The job token of
/// `melt deploy stop` sees only its own principal's services, so an empty provider answer proves nothing about a
/// replica the scheduler's principal started. This is the evidence that does not depend on a principal.
pub(crate) trait ProcessProbe {
    /// `Ok(true)` when no process of the incarnation exists. `Ok(false)` when one does. `Err` when the host cannot
    /// say, which is never read as gone.
    fn incarnation_gone(&self, incarnation: &str) -> Result<bool, String>;
}

/// The kernel's own answer: every process lists its cgroup in `<proc>/<pid>/cgroup`, and fastenv puts each
/// incarnation's processes in a cgroup named `inc-<incarnation id>`. A process that exists is in it, so a scan that
/// finds no member proves none runs. It is read for every pid, so a process of another user counts.
pub(crate) struct ProcCgroups {
    proc: std::path::PathBuf,
}

impl ProcCgroups {
    pub(crate) fn host() -> ProcCgroups {
        ProcCgroups {
            proc: "/proc".into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn at(proc: &Path) -> ProcCgroups {
        ProcCgroups {
            proc: proc.to_owned(),
        }
    }

    /// Whether this scan can see every process of the host: it runs in the host's own pid namespace, and `/proc`
    /// does not hide other users' processes (`hidepid`). A scan that cannot is no proof that a process is gone.
    fn sees_every_process(&self) -> Result<(), String> {
        let read = |name: &str| {
            fs::read_to_string(self.proc.join(name))
                .map_err(|e| format!("cannot read {}/{name}: {e}", self.proc.display()))
        };
        // `NSpid:` lists the pid in each namespace, outermost first. More than one means a nested namespace.
        let status = read("self/status")?;
        let nspid = status
            .lines()
            .find_map(|l| l.strip_prefix("NSpid:"))
            .ok_or("this process reports no NSpid")?;
        if nspid.split_whitespace().count() != 1 {
            return Err("this process runs in a nested pid namespace".into());
        }
        let mounts = read("self/mountinfo")?;
        let hidden = mounts.lines().any(|l| {
            l.split(' ').nth(4) == Some("/proc")
                && l.split([' ', ',']).any(|o| {
                    o.strip_prefix("hidepid=")
                        .is_some_and(|v| !matches!(v, "0" | "off"))
                })
        });
        if hidden {
            return Err("this host hides other users' processes (hidepid on /proc)".into());
        }
        Ok(())
    }
}

impl ProcessProbe for ProcCgroups {
    fn incarnation_gone(&self, incarnation: &str) -> Result<bool, String> {
        let name = format!("inc-{incarnation}");
        self.sees_every_process()?;
        let entries = fs::read_dir(&self.proc)
            .map_err(|e| format!("cannot list {}: {e}", self.proc.display()))?;
        let mut seen = 0usize;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot list {}: {e}", self.proc.display()))?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
            match fs::read_to_string(entry.path().join("cgroup")) {
                Ok(text) => {
                    seen += 1;
                    if text.lines().any(|l| l.split('/').any(|part| part == name)) {
                        return Ok(false);
                    }
                }
                // It ended while the scan ran.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "cannot read the cgroup of process {}: {e}",
                        entry.file_name().to_string_lossy()
                    ))
                }
            }
        }
        if seen == 0 {
            return Err(format!(
                "no process is listed under {}",
                self.proc.display()
            ));
        }
        Ok(true)
    }
}

/// The scheduler's durable record, with the incarnations this stop proved gone by the host's own evidence. The
/// provider's answer still wins when it says the incarnation is live.
struct ProvenGone {
    inner: ProviderRecord,
    gone: Mutex<BTreeSet<String>>,
}

impl DurableRecord for ProvenGone {
    fn current_generation(
        &self,
        principal: &str,
        scope: &Scope,
    ) -> Option<fastenv::backend::Generation> {
        self.inner.current_generation(principal, scope)
    }
    fn holds(&self, principal: &str, scope: &Scope, inc: &IncarnationId) -> bool {
        self.inner.holds(principal, scope, inc)
    }
    fn liveness(&self, principal: &str, scope: &Scope, inc: &IncarnationId) -> Liveness {
        match self.inner.liveness(principal, scope, inc) {
            Liveness::Live => Liveness::Live,
            other => {
                let proven = self
                    .gone
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(inc.as_str());
                if proven {
                    Liveness::Gone
                } else {
                    other
                }
            }
        }
    }
}

/// Release one replica's reservation under a lease of this stop's own. No scheduler runs (the caller holds its lock),
/// so a lease a killed one left is ended first, and this stop's own is ended after.
fn release_held(
    authority: &fastenv::reservations::Reservations,
    c: &crate::scheduler_wiring::WireConfig,
    deployment: &DeploymentId,
    replica: &Replica,
) -> Result<(), String> {
    let who = ControllerIdentity {
        principal: c.principal.clone(),
        deployment: deployment.clone(),
        session: SessionId::parse(&session_id(&c.deployment, "stop-release"))
            .map_err(|e| e.to_string())?,
    };
    let refused = |e: fastenv::reservations::ReservationError| format!("{e:?}");
    authority
        .expire_controller(&who.principal, deployment)
        .map_err(refused)?;
    let lease = authority.acquire_controller(&who).map_err(refused)?;
    let released = authority
        .release_replica(&who, lease.epoch, &replica.id)
        .map(|_| ())
        .map_err(refused);
    let _ = authority.expire_controller(&who.principal, deployment);
    released
}

/// What a stop has done so far, and what it could not prove stopped.
#[derive(Default)]
struct Outcome {
    lines: Vec<String>,
    left: Vec<String>,
}

/// Every provider name the spec itself starts, with its stop grace: the snapshot's tool job, then the jobs and
/// services in the reverse of the run order. A scaled service's own name is among them, and holds no process unless
/// an earlier release ran it unscaled.
fn names(spec: &Spec) -> Vec<(String, u64)> {
    let order = spec.order().unwrap_or_else(|_| {
        (0..spec.jobs.len())
            .map(Step::Job)
            .chain((0..spec.services.len()).map(Step::Service))
            .collect()
    });
    let tool = spec
        .snapshot
        .as_ref()
        .filter(|s| s.native.is_some())
        .map(|s| (s.tool_name(), 10));
    tool.into_iter()
        .chain(order.iter().rev().map(|step| {
            let w = match step {
                Step::Job(i) => &spec.jobs[*i],
                Step::Service(i) => &spec.services[*i],
            };
            (w.name.clone(), w.stop_grace_secs)
        }))
        .collect()
}

/// Stop every live incarnation under one name.
fn stop_name(
    backend: &dyn Backend,
    record: &Path,
    deployment: &DeploymentId,
    tier: &str,
    name: &str,
    grace_secs: u64,
) -> Result<Vec<String>, String> {
    let options = Options {
        stop_grace_secs: grace_secs,
        health_deadline: Duration::from_secs(grace_secs.saturating_add(STOP_MARGIN_SECS)),
        ..Options::default()
    };
    Deployer::new(backend, record.to_owned(), options)
        .stop_service(deployment, tier, name)
        .map(|stopped| stopped.iter().map(ToString::to_string).collect())
}

/// Why the last scheduler left the held replica `replica`, from its [`SCHEDULER_LEFT`] record. A record line of
/// another incarnation is an older one, and is not this replica's reason.
fn left_reason(left: &[LeftReplica], replica: &Replica) -> String {
    let inc = replica
        .incarnation
        .as_ref()
        .map_or_else(|| "none".into(), ToString::to_string);
    left.iter()
        .find(|l| l.id == replica.id && l.incarnation == inc)
        .map_or_else(
            || "the scheduler recorded no reason".to_owned(),
            |l| format!("the scheduler left it: {}", l.reason),
        )
}

/// The replicas the scheduler's record still holds, after no scheduler runs. A clean stop leaves none. One that is
/// left is stopped by its exact incarnation when this job token sees it. One it does not see is reported, with the
/// reason the scheduler recorded when it left it ([`SCHEDULER_LEFT`]) and the two ways to end it: a replica belongs
/// to the principal the scheduler ran as, so an empty answer proves nothing.
fn sweep_replicas(
    spec: &Spec,
    backend: &Arc<dyn Backend>,
    record: &Path,
    tier: &str,
    probe: &dyn ProcessProbe,
    out: &mut Outcome,
) {
    let held_state = spec.services.iter().any(|w| {
        w.native.scale.is_some()
            && super::scheduler_dir(spec, &w.name)
                .join("controllers")
                .exists()
    });
    if !held_state {
        return;
    }
    let configs = match wire_configs(spec) {
        Ok(c) => c,
        Err(rs) => {
            out.left.push(format!(
                "replicas: the scheduler's record cannot be read: {}",
                rs.join("; ")
            ));
            return;
        }
    };
    let left_path = stop_request(spec).with_file_name(SCHEDULER_LEFT);
    let left = read_scheduler_left(&left_path).unwrap_or_else(|e| {
        out.left.push(format!(
            "replicas: why the scheduler left them is unknown: {e}"
        ));
        Vec::new()
    });
    // The replicas this stop released, which leave the record.
    let mut released: BTreeSet<String> = BTreeSet::new();
    let seen = match SeenIncarnations::open(&stop_request(spec).with_file_name("incarnations.json"))
    {
        Ok(s) => Arc::new(s),
        Err(e) => {
            out.left.push(format!("replicas: {e}"));
            return;
        }
    };
    for c in &configs {
        if !c.state_dir.join("controllers").exists() {
            continue;
        }
        let held = DeploymentId::parse(&c.deployment)
            .map_err(|e| e.to_string())
            .and_then(|d| {
                let proven = Arc::new(ProvenGone {
                    inner: ProviderRecord {
                        backend: Arc::clone(backend),
                        seen: Arc::clone(&seen),
                    },
                    gone: Mutex::new(BTreeSet::new()),
                });
                let authority = open_authority(
                    c,
                    Arc::clone(&proven) as Arc<dyn DurableRecord>,
                    Arc::new(SystemClock),
                )?;
                Ok((
                    authority.replicas_of(&c.principal, &d),
                    d,
                    authority,
                    proven,
                ))
            });
        let (held, deployment, authority, proven) = match held {
            Ok(h) => h,
            Err(e) => {
                out.left.push(format!(
                    "{}: the scheduler's record cannot be read: {e}",
                    c.service
                ));
                continue;
            }
        };
        for replica in held
            .iter()
            .filter(|r| r.scope.service_id.as_str() == c.service)
        {
            let id = &replica.id;
            let observed = service_for(replica).and_then(|service_id| {
                let scope = Scope {
                    deployment_id: deployment.clone(),
                    service_id,
                };
                backend
                    .snapshot(&scope)
                    .map(|s| {
                        let views: Vec<Lifecycle> = s
                            .services
                            .iter()
                            .filter(|v| v.scope == scope)
                            .map(|v| v.lifecycle)
                            .collect();
                        (scope.service_id.to_string(), views)
                    })
                    .map_err(|e| format!("snapshot of {}: {e}", scope.service_id))
            });
            let (name, views) = match observed {
                Ok(o) => o,
                Err(e) => {
                    out.left
                        .push(format!("{id}: {e}. {}", left_reason(&left, replica)));
                    continue;
                }
            };
            let ended = !views.is_empty()
                && views.iter().all(|l| {
                    matches!(
                        l,
                        Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
                    )
                });
            if views.is_empty() || ended {
                let not_proven = |why: String| {
                    let reason = left_reason(&left, replica);
                    let end = match replica.incarnation.as_ref() {
                        Some(inc) => format!(
                            "Run `fastenv stop-incarnation {inc}` on the operator socket, then melt deploy stop <spec.yaml> again; or run melt deploy scheduler <spec.yaml>, then melt deploy stop <spec.yaml> again"
                        ),
                        None => "Run melt deploy scheduler <spec.yaml>, then melt deploy stop <spec.yaml> again".to_owned(),
                    };
                    format!(
                        "{id}: the scheduler's record holds it and this job token sees no service {name}, so it is not proven stopped{why}. Why it is held: {reason}. {end}"
                    )
                };
                let Some(inc) = replica.incarnation.as_ref() else {
                    out.left.push(not_proven(String::new()));
                    continue;
                };
                let proof = if ended {
                    Ok(format!("the provider reports incarnation {inc} ended"))
                } else {
                    match probe.incarnation_gone(inc.as_str()) {
                        Ok(true) => {
                            proven
                                .gone
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(inc.to_string());
                            Ok(format!(
                                "no process of incarnation {inc} exists on this host"
                            ))
                        }
                        Ok(false) => Err(format!(
                            " (a process of incarnation {inc} still runs on this host)"
                        )),
                        Err(e) => Err(format!(
                            " (the host cannot say whether incarnation {inc} runs: {e})"
                        )),
                    }
                };
                match proof {
                    Ok(why) => match release_held(&authority, c, &deployment, replica) {
                        Ok(()) => {
                            released.insert(id.clone());
                            out.lines.push(format!(
                                "{id}: already gone, {why}. Its reservation is released. Its enrolled certificate is not touched by stop"
                            ))
                        }
                        Err(e) => out.left.push(format!(
                            "{id}: already gone, {why}, but its reservation could not be released: {e}"
                        )),
                    },
                    Err(why) => out.left.push(not_proven(why)),
                }
                continue;
            }
            let grace = crate::scheduler_wiring::launcher_stop_grace_secs(&c.scale);
            match stop_name(backend.as_ref(), record, &deployment, tier, &name, grace) {
                Ok(stopped) => {
                    let did = if stopped.is_empty() {
                        "no process runs".to_string()
                    } else {
                        format!("stopped {}", stopped.join(", "))
                    };
                    out.lines.push(format!(
                        "{id}: {did}. The next melt deploy scheduler run revokes its certificate and releases it"
                    ));
                }
                Err(e) => out.left.push(format!("{id}: {e}")),
            }
        }
    }
    // A replica this stop released is no longer held, so its record line goes.
    if !released.is_empty() {
        let kept: Vec<LeftReplica> = left
            .into_iter()
            .filter(|l| !released.contains(&l.id))
            .collect();
        if let Err(e) = write_scheduler_left(&left_path, &kept) {
            out.left.push(format!("replicas: {e}"));
        }
    }
}

/// The incarnations a backup worker saw alive and did not see end ([`backup_worker_left`]), once no worker runs.
/// One this stop saw end is dropped from the record. Every other one is named as still running.
fn unseen_ends(
    spec: &Spec,
    backend: &dyn Backend,
    deployment: &DeploymentId,
    tool: &str,
    ended: &[String],
    out: &mut Outcome,
) -> Result<(), String> {
    let recorded = read_backup_worker_left(spec)?;
    if recorded.is_empty() {
        return Ok(());
    }
    // An incarnation this token's own view names as over.
    let over = ServiceId::parse(tool).ok().and_then(|service_id| {
        let scope = Scope {
            deployment_id: deployment.clone(),
            service_id,
        };
        let snap = backend.snapshot(&scope).ok()?;
        let view = snap.services.into_iter().find(|v| v.scope == scope)?;
        matches!(
            view.lifecycle,
            Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
        )
        .then(|| view.incarnation.map(|i| i.to_string()))?
    });
    let left: Vec<String> = recorded
        .into_iter()
        .filter(|i| !ended.contains(i) && over.as_ref() != Some(i))
        .collect();
    write_backup_worker_left(spec, &left)?;
    for i in left {
        out.left.push(format!(
            "{tool}: incarnation {i} is still running, because the backup worker did not observe its end ({}). Start melt deploy backup-worker <spec.yaml> again, which ends it, then run melt deploy stop <spec.yaml> again",
            backup_worker_left(spec).display()
        ));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The debug pause of the drain: a stop on this thread, once it has written the stop request, creates
    /// `<path>.paused` and waits for `<path>`.
    pub(super) static TEST_DRAIN_PAUSE: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn drain_pause() {
    let Some(go) = TEST_DRAIN_PAUSE.with(|p| p.borrow().clone()) else {
        return;
    };
    fs::write(go.with_extension("paused"), "").expect("the pause is marked");
    let until = Instant::now() + Duration::from_secs(60);
    while !go.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
thread_local! {
    /// The wait for the scheduler of a stop on this thread, in place of its real one, so a test can let it run out.
    pub(super) static TEST_SCHEDULER_WAIT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

/// `melt deploy stop` on a native spec. The code is 0 when nothing the spec started that this job token sees runs, and
/// 1 when a process could not be proven stopped, with one `could not stop:` line for each. A `not checked:` line names
/// what the token cannot see.
pub fn stop(spec: &Spec) -> Result<Report, String> {
    if !spec.fastenv_accounts.is_empty() {
        return super::accounts::stop(spec);
    }
    stop_with(spec, &ProcCgroups::host())
}

/// [`stop`] with the host's process evidence named, so a test can say which processes exist.
pub(crate) fn stop_with(spec: &Spec, probe: &dyn ProcessProbe) -> Result<Report, String> {
    let deployment = spec
        .fastenv
        .as_ref()
        .ok_or("fastenv: section missing")?
        .deployment
        .clone();
    let deployment = DeploymentId::parse(&deployment).map_err(|e| e.to_string())?;
    let tier = spec.tier.clone().unwrap_or_default();
    let record = super::record_path(spec, &deployment);
    let mut out = Outcome::default();

    let path = stop_request(spec);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    fs::write(&path, b"stop\n").map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let mut bound = Duration::ZERO;
    for w in &spec.services {
        if let Some(scale) = scale_config(w) {
            out.lines.push(format!(
                "{}: the scheduler loop was asked to stop its replicas and exit",
                w.name
            ));
            bound = bound.max(replica_stop_bound(&scale));
        }
    }
    #[cfg(test)]
    drain_pause();
    let wait = bound + SCHEDULER_MARGIN;
    #[cfg(test)]
    let wait = TEST_SCHEDULER_WAIT.with(|w| w.get()).unwrap_or(wait);
    // Held to the end, so no scheduler starts replicas while the rest of the spec stops. One that still runs is
    // still draining through the jobs, services and brokers below, so nothing is ended under it.
    let Some(_scheduler) = wait_gone(spec, SCHEDULER_LOCK, wait)? else {
        out.lines.push(format!(
            "could not stop: melt deploy scheduler: the process still runs {} s after the stop request, so it and its replicas are not proven stopped. The rest of the deployment was left running, because the scheduler drains through it. Once the scheduler has exited, run melt deploy stop <spec.yaml> again",
            wait.as_secs()
        ));
        return Ok(Report {
            code: 1,
            lines: out.lines,
        });
    };

    let backend: Option<Arc<dyn Backend>> = match connect(spec) {
        Ok(b) => Some(Arc::new(b)),
        Err(e) => {
            out.left
                .push(format!("every job, service and replica of the spec: {e}"));
            None
        }
    };
    let names = names(spec);
    // Every incarnation this stop saw end.
    let mut ended: Vec<String> = Vec::new();
    if let Some(backend) = &backend {
        sweep_replicas(spec, backend, &record, &tier, probe, &mut out);
        for (name, grace) in &names {
            match stop_name(backend.as_ref(), &record, &deployment, &tier, name, *grace) {
                Ok(stopped) if stopped.is_empty() => {}
                Ok(stopped) => {
                    out.lines
                        .push(format!("{name}: stopped {}", stopped.join(", ")));
                    ended.extend(stopped);
                }
                Err(e) => out.left.push(format!("{name}: {e}")),
            }
        }
    }

    match wait_gone(spec, BACKUP_WORKER_LOCK, BACKUP_WORKER_BOUND)? {
        None => out.left.push(format!(
            "melt deploy backup-worker: the process still runs {} s after the stop request",
            BACKUP_WORKER_BOUND.as_secs()
        )),
        // A backup that was in progress may have started one more tool job before the worker exited.
        Some(_held) => {
            if let (Some(backend), Some(snap)) = (&backend, &spec.snapshot) {
                let tool = snap.tool_name();
                match stop_name(backend.as_ref(), &record, &deployment, &tier, &tool, 10) {
                    Ok(stopped) => ended.extend(stopped),
                    Err(e) => out.left.push(format!("{tool}: {e}")),
                }
            }
            if let (Some(backend), Some(snap)) = (&backend, &spec.snapshot) {
                let tool = snap.tool_name();
                if let Err(e) =
                    unseen_ends(spec, backend.as_ref(), &deployment, &tool, &ended, &mut out)
                {
                    out.left.push(format!("{tool}: {e}"));
                }
            }
        }
    }

    // What this stop's token cannot see. A spec with a snapshot may run a backup worker, under its own principal.
    let unchecked = spec.snapshot.as_ref().map(|snap| {
        format!(
            "not checked: melt deploy backup-worker: its tool jobs ({}) run under that worker's own provider principal, which this job token cannot see. One that a killed worker left runs until a backup worker starts under that principal, or until its time limit",
            snap.tool_name()
        )
    });

    // Last: the services above dial these brokers until they are gone.
    match crate::deploy::pg_rotation::stop(spec) {
        Ok(l) => out.lines.extend(l),
        Err(e) => out.left.push(e),
    }

    let code = if out.left.is_empty() { 0 } else { 1 };
    if out.left.is_empty() {
        let what = if unchecked.is_some() {
            "no process that this stop could check runs"
        } else {
            "no process of the spec runs"
        };
        out.lines
            .push(format!("{what}. Volumes, secrets and records stay"));
    }
    out.lines.extend(unchecked);
    out.lines
        .extend(out.left.iter().map(|l| format!("could not stop: {l}")));
    Ok(Report {
        code,
        lines: out.lines,
    })
}
