//! Case bodies for the Limits and Recovery inventory rows (feature
//! `fastenv-native-service-case-bodies-limits-and-inventories`).
//!
//! Canonical documents: the scenario table and the inventory paragraph in
//! `docs/technical/runtime-architecture/11-testing.md`.
//!
//! Both cases run real workloads: `/bin/sh` scripts the provider starts as a service. A provider that
//! starts no process, such as the journal fixture, does not advertise the native profiles, so the
//! runner reports these cases from its capability set and never runs them there.
//!
//! `limits-oom-cpu-pids-and-observed-disk` starts one service per limit, each driving only that limit,
//! and reads the limit the server reports with the service's own exit (the lifecycle note the server
//! writes from the run cgroup's kernel counters, `run_cgroup::limit_note`). A memory group OOM, CPU
//! throttling and a refused fork are each checked separately, with a no-limit control. Observed disk
//! (feature `fastenv-observed-disk-in-snapshot`) is read from the snapshot's `disk`, the use the server
//! walked in the job's writable volume: a job that writes past its `limits.disk_bytes` is not refused,
//! because an observed bound is never a hard one, and is reported over it. A control job inside the
//! same bound is reported not over. A server that reports no disk use leaves the case not covered.
//!
//! The case does not wait on the host's other disk work. A disk job flushes only the file it wrote
//! (`sync FILE`): a bare `sync` flushes every filesystem of the host and took longer than the whole
//! deadline on a busy one. Each service's deadline grows with the io pressure seen while waiting, up to
//! a stated bound, and every failure of the case ends with the io pressure it saw ("The limits case on
//! a busy disk" in `crates/fastenv/docs/service-seam.md`).
//!
//! The inventory case below allows for a busy disk in the same way.
//!
//! `recovery-process-mount-pin-and-credential-inventories` takes the four inventories of a live run:
//! processes and cgroups (read from the host, not from the server), stored operations (read back from
//! the server), mounts (the host's own mount table) and credentials (the modes the server grants). It
//! pins the running process by pidfd and proves the server's stop ended exactly that process. The
//! inventories after a restart need a harness that can restart its server, and the case says so by name.
//! Its waits follow the host's io pressure ("The inventory case on a busy disk" in
//! `crates/fastenv/docs/service-seam.md`), and every failure of it ends with the pressure it saw.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::*;
use crate::conformance::VolumeControl;
use crate::recovery::{cgroup_members, mounts_naming, LinuxProbe, ProcessProbe};
use crate::run_cgroup::LIMIT_NOTE_PREFIX;

/// How long a service is given to end on its own on a host that loses no time to io.
const EXIT_WAIT: Duration = Duration::from_secs(60);

/// The longest a service is given to end, however stalled the host's io is.
const EXIT_WAIT_MAX: Duration = Duration::from_secs(180);

/// The `full` io pressure of the host over the last ten seconds, in percent: the share of that time in
/// which every task that had work to do was waiting for io. `None` where the kernel reports none.
fn io_full_avg10(proc_root: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(proc_root.join("pressure/io")).ok()?;
    let line = text.lines().find_map(|l| l.strip_prefix("full "))?;
    let value = line
        .split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?;
    value.parse().ok().filter(|v: &f64| v.is_finite())
}

/// The deadline of a wait of `base` when the highest `full` io pressure seen is `full` percent: `base`
/// stretched by the share of time the host lost to io, `base / (1 - full/100)`, and never past `max`.
fn stretched(base: Duration, max: Duration, full: f64) -> Duration {
    let left = 1.0 - full.clamp(0.0, 100.0) / 100.0;
    let secs = base.as_secs_f64() / left;
    Duration::from_secs_f64(secs.min(max.as_secs_f64()))
}

/// The deadline of a service: [`EXIT_WAIT`] [`stretched`] up to [`EXIT_WAIT_MAX`].
fn exit_deadline(full: f64) -> Duration {
    stretched(EXIT_WAIT, EXIT_WAIT_MAX, full)
}

/// The host's io pressure, as a failure of the limits and inventory cases names it.
fn io_pressure_report(proc_root: &Path) -> String {
    match std::fs::read_to_string(proc_root.join("pressure/io")) {
        Ok(text) => format!(
            "host io pressure at the failure: {}",
            text.lines().collect::<Vec<_>>().join("; ")
        ),
        Err(e) => format!("host io pressure at the failure: not read ({e})"),
    }
}

/// The bounds every service here declares. The server admits no workload that leaves memory, CPU,
/// pids or disk unbounded, so each run tightens only the one limit it drives. A disk bound is declared
/// only to a provider that declares one; any other refuses it (`unproven-disk-bound-is-refused`).
fn bounded(ctx: &Ctx) -> Limits {
    Limits {
        memory_bytes: Some(128 << 20),
        cpus: Some(1.0),
        pids: Some(64),
        disk_bytes: ctx.caps.disk.map(|_| 64 << 20),
        wall_clock_secs: None,
    }
}

fn shell(ctx: &Ctx, tag: &str, script: &str, limits: Limits) -> ServiceSpec {
    let mut s = spec(ctx, tag);
    s.command = vec!["/bin/sh".into(), "-c".into(), script.into()];
    s.limits = limits;
    s
}

/// A started service and what `activate` answered.
struct Started {
    run: Running,
    result: Value,
    requests: Vec<(Envelope, Operation)>,
}

fn launch(ctx: &Ctx, prefix: &str, service: ServiceSpec) -> Result<Started, CaseError> {
    launch_in(ctx, new_scope(prefix), service)
}

fn launch_in(ctx: &Ctx, scope: Scope, service: ServiceSpec) -> Result<Started, CaseError> {
    let s = session();
    let mut requests = Vec::new();
    let mut go = |e: Envelope| -> Result<Operation, CaseError> {
        let op = submit(ctx, &e)?;
        requests.push((e, op.clone()));
        Ok(op)
    };
    go(env(
        &s,
        &scope,
        None,
        None,
        Mutation::Create { spec: service },
    ))?;
    go(env(&s, &scope, Some(1), None, Mutation::Prepare))?;
    let inc = view(ctx, &scope)?
        .incarnation
        .ok_or_else(|| CaseError::Fail("prepare produced no incarnation".into()))?;
    let op = go(env(&s, &scope, Some(1), Some(&inc), Mutation::Activate))?;
    let result = match &op.state {
        OperationState::Succeeded { result } => result.clone(),
        other => return Err(CaseError::Fail(format!("activate answered {other:?}"))),
    };
    Ok(Started {
        run: Running {
            session: s,
            scope,
            inc,
        },
        result,
        requests,
    })
}

fn remove(ctx: &Ctx, r: &Running) {
    let _ = ctx.backend.submit(&env(
        &r.session,
        &r.scope,
        None,
        Some(&r.inc),
        Mutation::Remove,
    ));
}

/// Wait until the service's incarnation has ended on its own, and return its view. The deadline
/// follows the host's io pressure ([`exit_deadline`]), and a service that outlives it is reported with
/// the pressure seen.
fn ended(ctx: &Ctx, r: &Running) -> Result<ServiceView, CaseError> {
    let started = Instant::now();
    let mut peak: Option<f64> = None;
    loop {
        let v = view(ctx, &r.scope)?;
        if v.incarnation.as_ref() == Some(&r.inc)
            && matches!(v.lifecycle, Lifecycle::Exited | Lifecycle::Failed)
        {
            return Ok(v);
        }
        if let Some(full) = io_full_avg10(&ctx.proc_root) {
            peak = Some(peak.map_or(full, |p| p.max(full)));
        }
        let deadline = exit_deadline(peak.unwrap_or(0.0));
        if started.elapsed() >= deadline {
            let seen = match peak {
                Some(p) => {
                    format!("the highest full io pressure while waiting was {p:.2}% (avg10)")
                }
                None => "the host reported no io pressure while waiting".into(),
            };
            return Err(CaseError::Fail(format!(
                "{:?} did not end within {}s: it is {:?}; {seen}; the deadline is {}s, stretched by that pressure up to {}s",
                r.scope.service_id,
                deadline.as_secs(),
                v.lifecycle,
                EXIT_WAIT.as_secs(),
                EXIT_WAIT_MAX.as_secs(),
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The limit events the server reported with an exit, by name.
fn reported(v: &ServiceView) -> Vec<String> {
    v.note
        .as_deref()
        .and_then(|n| n.strip_prefix(LIMIT_NOTE_PREFIX))
        .map(|rest| {
            rest.split(';')
                .filter_map(|p| p.split_whitespace().next())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Run `script` under `limits` until it ends on its own, then remove it. Returns the exit view.
fn drive(ctx: &Ctx, tag: &str, script: &str, limits: Limits) -> Result<ServiceView, CaseError> {
    let started = launch(ctx, tag, shell(ctx, tag, script, limits))?;
    let v = ended(ctx, &started.run);
    remove(ctx, &started.run);
    v
}

/// The control every body starts with: `/bin/sh -c "exit 0"` runs and exits 0. A provider whose job root
/// holds no shell (a server with no admitted image and no read-only host binds gives a job an empty
/// scratch root) cannot run these workloads, and the case says that by name instead of failing.
fn shell_runs(ctx: &Ctx, tag: &str) -> Result<ServiceView, CaseError> {
    let started = launch(ctx, tag, shell(ctx, tag, "exit 0", bounded(ctx)))?;
    if host_pid(&started.result).is_none() {
        remove(ctx, &started.run);
        return Err(CaseError::NotObservable(format!(
            "the provider names no host pid for an activated incarnation (activate answered {}), so it starts no process whose limits or inventories could be observed",
            started.result
        )));
    }
    let v = ended(ctx, &started.run);
    remove(ctx, &started.run);
    let v = v?;
    match v.exit {
        Some(ExitView::Code(0)) => {
            ctx.check(true, String::new)?;
            Ok(v)
        }
        other => Err(CaseError::NotObservable(format!(
            "the provider's job root runs no /bin/sh: the control service `/bin/sh -c \"exit 0\"` ended {other:?} ({:?}); a job with no admitted image gets an empty scratch root, so the server needs read-only host_binds of /usr, /bin and /lib, or an admitted image with a shell, before these workloads can run",
            v.lifecycle
        ))),
    }
}

/// A failure, ended with the io pressure the host reports as the case fails. Any other outcome is
/// unchanged.
fn naming_io_pressure(ctx: &Ctx, e: CaseError) -> CaseError {
    match e {
        CaseError::Fail(reason) => {
            CaseError::Fail(format!("{reason}; {}", io_pressure_report(&ctx.proc_root)))
        }
        other => other,
    }
}

// ---- limits-oom-cpu-pids-and-observed-disk ---------------------------------------------------------

pub(super) fn limits(ctx: &Ctx) -> R {
    limits_checks(ctx).map_err(|e| naming_io_pressure(ctx, e))
}

fn limits_checks(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let mut verified = Vec::new();

    // Control: a service that ends at once, well inside its bounds, reports no limit event.
    let v = shell_runs(ctx, "lim-control")?;
    ctx.check(reported(&v).is_empty(), || {
        format!("a service inside its bounds reported {:?}", v.note)
    })?;

    // Memory: a 32 MiB group holds a shell that tries to keep 256 MiB. The group is OOM killed, and the
    // server says so with the exit; the exit code alone would not tell an OOM from any other SIGKILL.
    let v = drive(
        ctx,
        "lim-oom",
        "x=$(head -c 268435456 /dev/zero | tr '\\000' a); echo survived ${#x}",
        Limits {
            memory_bytes: Some(32 << 20),
            ..bounded(ctx)
        },
    )?;
    let names = reported(&v);
    ctx.check(names.iter().any(|n| n == "oom-killed"), || {
        format!(
            "the memory-bound service ended {:?} with note {:?}: no OOM kill was reported",
            v.exit, v.note
        )
    })?;
    ctx.check(
        v.note.as_deref().is_some_and(|n| n.contains("group=true")),
        || format!("the OOM kill was not a group kill: {:?}", v.note),
    )?;
    ctx.check(v.exit != Some(ExitView::Code(0)), || {
        "an OOM-killed service reported a clean exit".into()
    })?;
    ctx.check(!names.iter().any(|n| n == "pids-refused"), || {
        format!("the memory run reported a pid refusal: {:?}", v.note)
    })?;
    verified.push("memory group OOM");

    // CPU: a tenth of a CPU holds a busy loop for two seconds. The group is throttled, nothing is
    // killed, and the service exits 0 on its own.
    let v = drive(
        ctx,
        "lim-cpu",
        "end=$(( $(date +%s) + 2 )); while [ $(date +%s) -lt $end ]; do i=0; while [ $i -lt 2000 ]; do i=$((i+1)); done; done; exit 0",
        Limits {
            cpus: Some(0.1),
            ..bounded(ctx)
        },
    )?;
    let names = reported(&v);
    ctx.check(names.iter().any(|n| n == "cpu-throttled"), || {
        format!("the CPU-bound service reported {:?}: no throttling", v.note)
    })?;
    ctx.check(!names.iter().any(|n| n == "oom-killed"), || {
        format!("throttling was reported as an OOM kill: {:?}", v.note)
    })?;
    ctx.check(v.exit == Some(ExitView::Code(0)), || {
        format!(
            "a throttled service did not exit 0 on its own: {:?}",
            v.exit
        )
    })?;
    verified.push("CPU throttling");

    // Pids: eight processes at most, and the shell tries to start thirty-two. The kernel refuses the
    // forks, nothing is OOM killed, and the shell ends on its own.
    let v = drive(
        ctx,
        "lim-pids",
        "i=0; while [ $i -lt 32 ]; do sleep 5 & i=$((i+1)); done; exit 0",
        Limits {
            pids: Some(8),
            ..bounded(ctx)
        },
    )?;
    let names = reported(&v);
    ctx.check(names.iter().any(|n| n == "pids-refused"), || {
        format!(
            "the pid-bound service ended {:?} with {:?}: no refused fork was reported",
            v.exit, v.note
        )
    })?;
    ctx.check(!names.iter().any(|n| n == "oom-killed"), || {
        format!("a pid refusal was reported as an OOM kill: {:?}", v.note)
    })?;
    verified.push("pid creation refusal");

    observed_disk(ctx, &mut verified)?;
    Ok(())
}

/// The bytes the over-bound job writes, and the bound it declares. The control writes a sixteenth of it.
const DISK_LIMIT: u64 = 1 << 20;
const DISK_WRITE: u64 = 4 << 20;

/// The disk job: write `bytes` into the volume, flush that file and exit 0. The flush names the file,
/// so the job waits for its own writes and not for the host's.
fn disk_script(bytes: u64) -> String {
    format!("head -c {bytes} /dev/zero > /data/fill && sync /data/fill && exit 0")
}

/// Run `script` in a fresh operator volume mounted at `/data`, under `disk_bytes`, until it ends. Returns
/// the exit view, which carries the server's disk report.
fn drive_in_volume(
    ctx: &Ctx,
    vc: &dyn VolumeControl,
    tag: &str,
    script: &str,
) -> Result<ServiceView, CaseError> {
    let scope = new_scope(tag);
    let name = vc
        .provision(&scope)
        .map_err(|e| CaseError::Fail(format!("the operator could not provision a volume: {e}")))?;
    let mut sp = shell(
        ctx,
        tag,
        script,
        Limits {
            disk_bytes: Some(DISK_LIMIT),
            ..bounded(ctx)
        },
    );
    sp.volumes = vec![VolumeMount {
        name,
        path: "/data".into(),
        read_only: false,
        before_service: None,
    }];
    let started = launch_in(ctx, scope, sp)?;
    let v = ended(ctx, &started.run);
    remove(ctx, &started.run);
    v
}

/// Observed disk. A server that declares no disk bound has none to overshoot, and one that declares a
/// hard bound refuses the write, which is the storage case's to prove. One that declares an observed
/// bound lets the write past it happen and must report it with the incarnation.
fn observed_disk(ctx: &Ctx, verified: &mut Vec<&str>) -> R {
    let held = |verified: &[&str]| {
        format!(
            "{} verified against the server ({} assertions)",
            verified.join(", "),
            ctx.assertions()
        )
    };
    match ctx.caps.disk {
        Some(DiskBound::Observed) => {}
        other => {
            return Err(CaseError::NotObservable(format!(
                "{}; observed-disk overshoot is not observable: the server declares disk {other:?}, not an observed bound",
                held(verified)
            )))
        }
    }
    let vc = ctx.volumes.ok_or_else(|| {
        CaseError::NotObservable(format!(
            "{}; observed-disk overshoot is not observable: this harness provisions no operator volume (the server under test serves no volumes integration), so a job has nowhere its disk use is observed",
            held(verified)
        ))
    })?;
    let unreported = |v: &ServiceView, verified: &[&str]| {
        CaseError::NotObservable(format!(
            "{}; observed-disk overshoot is not observable: the server reports no disk use for incarnation {:?}, which wrote to a writable volume, in its snapshot",
            held(verified),
            v.incarnation
        ))
    };

    // Over: the job writes four times its declared bound. An observed bound refuses nothing, so the write
    // succeeds and the job exits 0; the server reports the bytes and that they are over the bound.
    let script = disk_script(DISK_WRITE);
    let v = drive_in_volume(ctx, vc, "lim-disk", &script)?;
    ctx.check(v.exit == Some(ExitView::Code(0)), || {
        format!(
            "the job writing past an observed disk bound did not exit 0 ({:?}, {:?}): an observed bound refuses no write",
            v.exit, v.note
        )
    })?;
    let Some(d) = v.disk.clone() else {
        return Err(unreported(&v, verified));
    };
    ctx.check(d.bound == DiskBound::Observed, || {
        format!(
            "a server declaring an observed disk bound reported {:?} for the job",
            d.bound
        )
    })?;
    ctx.check(d.limit_bytes == Some(DISK_LIMIT), || {
        format!(
            "the report names the bound {:?}, not the declared {DISK_LIMIT}",
            d.limit_bytes
        )
    })?;
    ctx.check(d.bytes >= DISK_WRITE, || {
        format!(
            "the job wrote {DISK_WRITE} bytes and the server observed {}",
            d.bytes
        )
    })?;
    ctx.check(d.over, || {
        format!(
            "{} bytes against a bound of {DISK_LIMIT} were not reported over it: {d:?}",
            d.bytes
        )
    })?;

    // Under: the same bound, a sixteenth of it written. The report is not over, so `over` is read and not
    // constant.
    let script = disk_script(DISK_LIMIT / 16);
    let v = drive_in_volume(ctx, vc, "lim-disk-under", &script)?;
    ctx.check(v.exit == Some(ExitView::Code(0)), || {
        format!(
            "the job inside its disk bound ended {:?}, {:?}",
            v.exit, v.note
        )
    })?;
    let Some(d) = v.disk.clone() else {
        return Err(unreported(&v, verified));
    };
    ctx.check(!d.over && d.bound == DiskBound::Observed, || {
        format!("a job inside its observed disk bound was reported {d:?}")
    })?;
    verified.push("observed-disk overshoot");
    ctx.check(true, String::new)
}

// ---- recovery-process-mount-pin-and-credential-inventories ------------------------------------------

fn host_pid(result: &Value) -> Option<u32> {
    result
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
}

/// How long a cgroup is given to empty on a host that loses no time to io, and the longest it is given.
const EMPTY_WAIT: Duration = Duration::from_secs(10);
const EMPTY_WAIT_MAX: Duration = Duration::from_secs(30);

/// Wait until `dir` holds no member, or is gone, for [`EMPTY_WAIT`] [`stretched`] by the io pressure
/// seen while waiting. Returns the members it still holds.
fn emptied(ctx: &Ctx, dir: &Path) -> Result<Vec<u32>, CaseError> {
    let started = Instant::now();
    let mut peak = 0.0_f64;
    loop {
        let left = cgroup_members(dir)
            .map_err(|e| CaseError::Fail(format!("{}: {e}", dir.display())))?
            .unwrap_or_default();
        peak = peak.max(io_full_avg10(&ctx.proc_root).unwrap_or(0.0));
        if left.is_empty() || started.elapsed() >= stretched(EMPTY_WAIT, EMPTY_WAIT_MAX, peak) {
            return Ok(left);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn inventories(ctx: &Ctx) -> R {
    inventory_checks(ctx).map_err(|e| naming_io_pressure(ctx, e))
}

fn inventory_checks(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let probe = LinuxProbe::new(Path::new("/sys/fs/cgroup"), "");
    let cgroup_fs = Path::new("/sys/fs/cgroup");
    let mut ops: Vec<(Envelope, Operation)> = Vec::new();
    shell_runs(ctx, "inv-control")?;

    // A: a long-lived service. B: an entrypoint that leaves a detached process behind and exits.
    let a = launch(
        ctx,
        "inv-live",
        shell(ctx, "inv-live", "exec sleep 300", bounded(ctx)),
    )?;
    ops.extend(a.requests.iter().cloned());
    let pid = host_pid(&a.result).ok_or_else(|| {
        CaseError::NotObservable(format!(
            "the provider names no host pid for a running incarnation (activate answered {}), so its process and cgroup cannot be inventoried",
            a.result
        ))
    })?;

    // Processes and cgroups, read from the host.
    let seen = crate::recovery::observe_proc(&ctx.proc_root, pid)
        .map_err(|e| CaseError::Fail(format!("observe {pid}: {e}")))?
        .ok_or_else(|| {
            CaseError::Fail(format!("the running incarnation's pid {pid} is not live"))
        })?;
    let want = format!("inc-{}", a.run.inc);
    ctx.check(seen.cgroup.ends_with(&want), || {
        format!(
            "pid {pid} runs in {:?}, not in its incarnation's cgroup {want}",
            seen.cgroup
        )
    })?;
    let a_dir = cgroup_fs.join(seen.cgroup.trim_start_matches('/'));
    let root: PathBuf = a_dir
        .parent()
        .ok_or_else(|| CaseError::Fail(format!("{} has no parent", a_dir.display())))?
        .to_path_buf();
    let members = cgroup_members(&a_dir)
        .map_err(|e| CaseError::Fail(format!("{}: {e}", a_dir.display())))?
        .unwrap_or_default();
    ctx.check(members.contains(&pid), || {
        format!(
            "{} lists {members:?}, not the running pid {pid}",
            a_dir.display()
        )
    })?;

    // Pin: a pidfd holds the running process, and it is the one the server named.
    let pin = probe
        .pin(pid)
        .map_err(|e| CaseError::Fail(format!("pidfd of {pid}: {e}")))?
        .ok_or_else(|| CaseError::Fail(format!("pid {pid} exited before it was pinned")))?;
    let pinned = pin
        .observed()
        .map_err(|e| CaseError::Fail(format!("the pinned process: {e}")))?;
    ctx.check(pinned.as_ref() == Some(&seen), || {
        format!("the pinned process is {pinned:?}, not {seen:?}")
    })?;

    // Mounts: the job's mounts live in its own namespace. The host's table names no incarnation.
    let host_mounts = std::fs::read_to_string(ctx.proc_root.join("self/mountinfo"))
        .map_err(|e| CaseError::Fail(format!("the host mount table: {e}")))?;
    let job_mounts = std::fs::read_to_string(ctx.proc_root.join(pid.to_string()).join("mountinfo"))
        .map_err(|e| CaseError::Fail(format!("the job's mount table: {e}")))?;
    ctx.check(!job_mounts.trim().is_empty(), || {
        "the running job's mount table is empty".into()
    })?;
    ctx.check(
        mounts_naming(&host_mounts, a.run.inc.as_str()).is_empty(),
        || {
            format!(
                "the host mount table names the running incarnation: {:?}",
                mounts_naming(&host_mounts, a.run.inc.as_str())
            )
        },
    )?;

    // B leaves `sleep` behind in a new session. The server must not leave it running.
    let b = launch(
        ctx,
        "inv-left",
        shell(
            ctx,
            "inv-left",
            "setsid sleep 300 </dev/null >/dev/null 2>&1 & exit 0",
            bounded(ctx),
        ),
    )?;
    ops.extend(b.requests.iter().cloned());
    let bv = ended(ctx, &b.run)?;
    ctx.check(bv.exit == Some(ExitView::Code(0)), || {
        format!("the entrypoint that left a process exited {:?}", bv.exit)
    })?;
    let b_dir = root.join(format!("inc-{}", b.run.inc));
    let left = emptied(ctx, &b_dir)?;
    ctx.check(left.is_empty(), || {
        format!(
            "{} still holds {left:?} after its incarnation exited: a leftover process is not reconciled",
            b_dir.display()
        )
    })?;

    // Stopping A ends exactly the pinned process, and its cgroup empties.
    let stop = env(
        &a.run.session,
        &a.run.scope,
        None,
        Some(&a.run.inc),
        Mutation::Stop { grace_secs: 1 },
    );
    let op = submit(ctx, &stop)?;
    ops.push((stop, op));
    let left = emptied(ctx, &a_dir)?;
    ctx.check(left.is_empty(), || {
        format!("{} still holds {left:?} after stop", a_dir.display())
    })?;
    let after = pin
        .observed()
        .map_err(|e| CaseError::Fail(format!("the pinned process: {e}")))?;
    ctx.check(after.is_none(), || {
        format!("the pinned process is still live after stop: {after:?}")
    })?;
    let av = view(ctx, &a.run.scope)?;
    ctx.check(
        matches!(av.lifecycle, Lifecycle::Exited | Lifecycle::Failed),
        || format!("after stop the service is {:?}", av.lifecycle),
    )?;

    // Remove both. The host table still names neither incarnation, and both cgroups hold nothing.
    for r in [&a.run, &b.run] {
        let e = env(&r.session, &r.scope, None, Some(&r.inc), Mutation::Remove);
        let op = submit(ctx, &e)?;
        ops.push((e, op));
    }
    let host_mounts = std::fs::read_to_string(ctx.proc_root.join("self/mountinfo"))
        .map_err(|e| CaseError::Fail(format!("the host mount table: {e}")))?;
    for (r, dir) in [(&a.run, &a_dir), (&b.run, &b_dir)] {
        let named = mounts_naming(&host_mounts, r.inc.as_str());
        ctx.check(named.is_empty(), || {
            format!("a removed incarnation's mount is retained on the host: {named:?}")
        })?;
        let left = emptied(ctx, dir)?;
        ctx.check(left.is_empty(), || {
            format!("{} holds {left:?} after remove", dir.display())
        })?;
    }

    // Stored operations: every request reads back as the operation it answered.
    for (e, op) in &ops {
        let stored = ctx.backend.operation(&e.session, &e.request)?;
        ctx.check(&stored == op, || {
            format!(
                "{} reads back as {stored:?}, not the {op:?} it answered",
                e.body.op()
            )
        })?;
    }

    // Credentials: what the server grants. A mode other than `none` is a credential the inventory
    // must reconcile, and no harness here can observe a lease.
    let modes = &ctx.caps.credential_modes;
    if modes.iter().any(|m| m != "none") {
        return Err(CaseError::NotObservable(format!(
            "the server grants credential modes {modes:?}, and this harness observes no credential lease or activation receipt, so the credential inventory cannot be reconciled"
        )));
    }

    // The inventories after a restart: the server is reopened on the same journal, every stored
    // operation reads back, no removed incarnation's mount or process is revived, and an activated
    // process is either adopted, pinned by pidfd, with no second incarnation, or, where the provider
    // declares no adoption, gone with its server and its incarnation ended once. That needs a
    // harness that restarts its server.
    let Some(f) = ctx.faults else {
        return Err(CaseError::NotObservable(format!(
            "the live inventories held against the server ({} assertions: processes and cgroups, a pidfd pin, stored operations, host mounts, credential modes {modes:?}); the inventories after a recovery are not observable: this harness cannot restart its server, so an adopted process pinned by pidfd, the cgroup sweep and retained mounts are never reconciled after a restart",
            ctx.assertions()
        )));
    };
    // C: a long-lived service that is running when the server dies.
    let base = ctx.backend.snapshot(&new_scope("head"))?.cursor;
    let c = launch(
        ctx,
        "inv-restart",
        shell(ctx, "inv-restart", "exec sleep 300", bounded(ctx)),
    )?;
    ops.extend(c.requests.iter().cloned());
    let c_pid = host_pid(&c.result).ok_or_else(|| {
        CaseError::Fail(format!(
            "activate named no host pid for a running incarnation: {}",
            c.result
        ))
    })?;
    let c_seen = crate::recovery::observe_proc(&ctx.proc_root, c_pid)
        .map_err(|e| CaseError::Fail(format!("observe {c_pid}: {e}")))?
        .ok_or_else(|| CaseError::Fail(format!("the running pid {c_pid} is not live")))?;
    let c_pin = probe
        .pin(c_pid)
        .map_err(|e| CaseError::Fail(format!("pidfd of {c_pid}: {e}")))?
        .ok_or_else(|| CaseError::Fail(format!("pid {c_pid} exited before it was pinned")))?;
    let c_dir = cgroup_fs.join(c_seen.cgroup.trim_start_matches('/'));

    f.restart().map_err(CaseError::Fail)?;

    // Stored operations: every request still reads back as the operation it answered.
    for (e, op) in &ops {
        let stored = ctx.backend.operation(&e.session, &e.request)?;
        ctx.check(&stored == op, || {
            format!(
                "after the restart {} reads back as {stored:?}, not the {op:?} it answered",
                e.body.op()
            )
        })?;
    }
    // Mounts and processes: nothing removed is revived.
    let host_mounts = std::fs::read_to_string(ctx.proc_root.join("self/mountinfo"))
        .map_err(|e| CaseError::Fail(format!("the host mount table: {e}")))?;
    for (r, dir) in [(&a.run, &a_dir), (&b.run, &b_dir)] {
        let named = mounts_naming(&host_mounts, r.inc.as_str());
        ctx.check(named.is_empty(), || {
            format!("after the restart a removed incarnation's mount is on the host: {named:?}")
        })?;
        let left = emptied(ctx, dir)?;
        ctx.check(left.is_empty(), || {
            format!("after the restart {} holds {left:?}", dir.display())
        })?;
    }
    ctx.check(
        mounts_naming(&host_mounts, c.run.inc.as_str()).is_empty(),
        || "after the restart the host mount table names the running incarnation".into(),
    )?;
    // No second incarnation: the service still names the one that was running.
    let cv = view(ctx, &c.run.scope)?;
    ctx.check(cv.incarnation.as_ref() == Some(&c.run.inc), || {
        format!(
            "after the restart the service names {:?}, not {}",
            cv.incarnation, c.run.inc
        )
    })?;

    if f.adoption().is_err() {
        // A provider that adopts no job (owner decision of 6 November 2026 for the Native provider):
        // the process died with its server, its cgroup holds nothing, the pinned process is gone,
        // the incarnation reads ended once with a reason and is never relaunched, and remove then
        // leaves nothing of it.
        let left = emptied(ctx, &c_dir)?;
        ctx.check(left.is_empty(), || {
            format!(
                "{} holds {left:?} after its server died: a process remains",
                c_dir.display()
            )
        })?;
        let still = c_pin
            .observed()
            .map_err(|e| CaseError::Fail(format!("the pinned process: {e}")))?;
        ctx.check(still.is_none(), || {
            format!("the pinned process {still:?} is still live after its server died")
        })?;
        ended_with_its_server(ctx, f, &c.run, base, "the running service")?;
        let e = env(
            &c.run.session,
            &c.run.scope,
            None,
            Some(&c.run.inc),
            Mutation::Remove,
        );
        submit(ctx, &e)?;
        let host_mounts = std::fs::read_to_string(ctx.proc_root.join("self/mountinfo"))
            .map_err(|e| CaseError::Fail(format!("the host mount table: {e}")))?;
        let named = mounts_naming(&host_mounts, c.run.inc.as_str());
        ctx.check(named.is_empty(), || {
            format!("after remove the ended incarnation's mount is on the host: {named:?}")
        })?;
        let left = emptied(ctx, &c_dir)?;
        return ctx.check(left.is_empty(), || {
            format!("{} holds {left:?} after remove", c_dir.display())
        });
    }

    // Adopted: the pinned process is the one still running, and stop ends exactly it.
    let still = c_pin
        .observed()
        .map_err(|e| CaseError::Fail(format!("the pinned process: {e}")))?;
    ctx.check(still.as_ref() == Some(&c_seen), || {
        format!("after the restart the pinned process is {still:?}, not {c_seen:?}")
    })?;
    ctx.check(cv.lifecycle == Lifecycle::Running, || {
        format!(
            "after the restart the adopted service is {:?}",
            cv.lifecycle
        )
    })?;
    let stop = env(
        &c.run.session,
        &c.run.scope,
        None,
        Some(&c.run.inc),
        Mutation::Stop { grace_secs: 1 },
    );
    submit(ctx, &stop)?;
    let left = emptied(ctx, &c_dir)?;
    ctx.check(left.is_empty(), || {
        format!("{} still holds {left:?} after stop", c_dir.display())
    })?;
    let gone = c_pin
        .observed()
        .map_err(|e| CaseError::Fail(format!("the pinned process: {e}")))?;
    ctx.check(gone.is_none(), || {
        format!("the adopted process is still live after stop: {gone:?}")
    })?;
    let e = env(
        &c.run.session,
        &c.run.scope,
        None,
        Some(&c.run.inc),
        Mutation::Remove,
    );
    submit(ctx, &e)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deadline_follows_the_io_pressure_up_to_its_bound() {
        assert_eq!(exit_deadline(0.0), EXIT_WAIT);
        assert_eq!(exit_deadline(50.0), Duration::from_secs(120));
        assert_eq!(exit_deadline(75.0), EXIT_WAIT_MAX);
        assert_eq!(exit_deadline(100.0), EXIT_WAIT_MAX);
        assert_eq!(exit_deadline(-1.0), EXIT_WAIT);
        assert_eq!(exit_deadline(250.0), EXIT_WAIT_MAX);
        let empty = |full| stretched(EMPTY_WAIT, EMPTY_WAIT_MAX, full);
        assert_eq!(empty(0.0), EMPTY_WAIT);
        assert_eq!(empty(50.0), Duration::from_secs(20));
        assert_eq!(empty(90.0), EMPTY_WAIT_MAX);
    }

    #[test]
    fn the_io_pressure_is_the_full_line_and_a_failure_names_both() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(io_full_avg10(root.path()), None);
        assert!(io_pressure_report(root.path()).contains("not read"));
        std::fs::create_dir(root.path().join("pressure")).unwrap();
        std::fs::write(
            root.path().join("pressure/io"),
            "some avg10=72.00 avg60=60.00 avg300=30.00 total=2\nfull avg10=56.50 avg60=40.00 avg300=20.00 total=1\n",
        )
        .unwrap();
        assert_eq!(io_full_avg10(root.path()), Some(56.5));
        let said = io_pressure_report(root.path());
        assert!(
            said.contains("some avg10=72.00") && said.contains("full avg10=56.50"),
            "{said}"
        );
    }

    #[test]
    fn the_disk_job_flushes_only_its_own_file() {
        let script = disk_script(7);
        assert!(script.contains("&& sync /data/fill &&"), "{script}");
    }
}
