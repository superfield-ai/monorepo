//! Fault control against a real Native server (feature `fastenv-native-fault-control-restartable-server`).
//!
//! What runs here. `conformance::native::NativeHarness::start_with_faults` starts a throwaway version 1
//! server launched with the fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built from this workspace),
//! with the journal fault hook, the event retention and a launch-counting launcher as its only test
//! hooks. Each test drives its `FaultControl` against that server: the server stops as a daemon death
//! and reopens on the same root, the journal dies at each durable boundary of a real `prepare` (which
//! launches a real held job, the effect counted), a reply is lost after the server journaled it, and a
//! lower event retention makes an old cursor an explicit gap. The catalog's faults-using cases then run
//! against the same harness and must reach their bodies, never `not covered` for want of fault control.
//! Where the host does not allow a throwaway server, each of these tests prints `not run:` with its name
//! and the missing prerequisite, and fails instead under `FASTENV_HOST_GRANT=1`
//! (`support/native_start.rs`). The CI lane never starts them (`ci/not-run-in-ci.tsv`). One test needs no
//! grant and runs everywhere: it runs all the others against a launcher that does not exist, and fails on
//! any that returns without that line or has no row in the list.
//!
//! The Native provider declares no adoption (owner decision of 6 November 2026, feature
//! `fastenv-native-jobs-end-with-server`): every faults-using case passes, the four restart cases by
//! checking that the running job ended with its server.
//!
//! The defeat runs. A fault control whose restart does nothing leaves the journal dead after an injected
//! death, and the death-boundary check fails. A server that relaunches a dead job after a restart fails
//! the death-boundary case. A provider that declares adoption and does not adopt fails the uncertain-exec
//! case. A provider that declares no adoption and leaves a process in the ended incarnation's cgroup
//! fails the inventories case. Evidence tier: grant evidence from an unprotected developer host, advisory.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[path = "support/launcher.rs"]
mod launcher_rule;
#[path = "support/native_start.rs"]
mod native_start;

use fastenv::backend::*;
use fastenv::conformance::native::{Integrated, NativeHarness, NativeOptions, NO_ADOPTION};
use fastenv::conformance::{run_profile, FaultControl, Harness, Outcome, Subject, Workload};
use fastenv::journal::{fresh_uuid, Fault, Point};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;

fn parent() -> PathBuf {
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    launcher_rule::launcher()
}

fn start(what: &str) -> Option<NativeHarness> {
    native_start::started(
        NativeHarness::start_with_faults(&options()).map_err(|e| format!("{what}: {e}")),
    )
}

/// [`start`], with the server's own image admission against the local registry stand-in.
fn start_with_images(what: &str) -> Option<NativeHarness> {
    native_start::started(
        NativeHarness::start_integrated(
            &options(),
            Integrated {
                faults: true,
                registry: true,
                ..Integrated::default()
            },
        )
        .map_err(|e| format!("{what}: {e}")),
    )
}

fn options() -> NativeOptions {
    NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: Integrations {
                host_binds: ["/usr", "/bin", "/lib", "/lib64"]
                    .iter()
                    .filter(|p| Path::new(p).exists())
                    .map(|p| HostBind {
                        source: PathBuf::from(p),
                        target: PathBuf::from(p),
                    })
                    .collect(),
                ..Integrations::default()
            },
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    }
}

fn uuid() -> String {
    fresh_uuid().expect("random bytes")
}

fn session() -> SessionId {
    SessionId::parse(&uuid()).unwrap()
}

fn new_scope(prefix: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse("faults").unwrap(),
        service_id: ServiceId::parse(&format!("{prefix}-{}", &uuid()[..8])).unwrap(),
    }
}

fn env(s: &SessionId, scope: &Scope, gen: Option<u64>, body: Mutation) -> Envelope {
    Envelope {
        protocol: PROTOCOL_VERSION,
        session: s.clone(),
        request: RequestId::parse(&uuid()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: None,
        body,
    }
}

/// A long-lived `/bin/sh` service with every limit the server's admission requires.
fn service(b: &dyn Backend) -> ServiceSpec {
    let c = b.capabilities().expect("capabilities");
    ServiceSpec {
        image: Workload::default().image,
        command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()],
        env: Default::default(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(128 << 20),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: c.disk.map(|_| 64 << 20),
            wall_clock_secs: None,
        },
        tier: c.tiers.first().cloned().unwrap_or_else(|| "grant".into()),
        profile: c.profiles.first().cloned().unwrap_or_default(),
        credentials: Credentials {
            mode: c
                .credential_modes
                .first()
                .cloned()
                .unwrap_or_else(|| "none".into()),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

/// A created service and the `prepare` that launches its held job.
fn created(b: &dyn Backend, prefix: &str) -> Result<(Scope, Envelope), String> {
    created_as(b, prefix, Workload::default())
}

/// [`created`], of `workload`'s image.
fn created_as(
    b: &dyn Backend,
    prefix: &str,
    workload: Workload,
) -> Result<(Scope, Envelope), String> {
    let s = session();
    let scope = new_scope(prefix);
    let op = b
        .submit(&env(
            &s,
            &scope,
            None,
            Mutation::Create {
                spec: ServiceSpec {
                    image: workload.image,
                    ..service(b)
                },
            },
        ))
        .map_err(|e| format!("create: {e:?}"))?;
    if !op.is_succeeded() {
        return Err(format!("create did not succeed: {op:?}"));
    }
    Ok((scope.clone(), env(&s, &scope, Some(1), Mutation::Prepare)))
}

fn view(b: &dyn Backend, scope: &Scope) -> Result<ServiceView, String> {
    b.snapshot(scope)
        .map_err(|e| format!("snapshot: {e:?}"))?
        .services
        .into_iter()
        .find(|v| &v.scope == scope)
        .ok_or_else(|| format!("the snapshot has no service {scope:?}"))
}

fn drain(s: EventStream) -> (Vec<Event>, Option<(u64, Cursor)>) {
    let mut events = Vec::new();
    let mut gap = None;
    loop {
        match s.next(Duration::from_millis(200)) {
            Next::Item(StreamItem::Item(e)) => events.push(e),
            Next::Item(StreamItem::Gap {
                snapshot_revision,
                earliest_cursor,
            }) => gap = Some((snapshot_revision, earliest_cursor)),
            Next::Item(StreamItem::LogGap { .. }) | Next::Idle | Next::End(_) => break,
        }
    }
    (events, gap)
}

fn check(cond: bool, msg: impl FnOnce() -> String) -> Result<(), String> {
    if cond {
        Ok(())
    } else {
        Err(msg())
    }
}

/// The catalog's death-boundary case over a real `prepare`: the journal dies at each durable boundary,
/// the server restarts, and the request is answered from what was durable, with at most one launch,
/// the same way across a second death.
fn death_boundaries(b: &dyn Backend, f: &dyn FaultControl) -> Result<(), String> {
    let points = [
        ("intent", Point::BeforeWrite, Fault::Crash),
        ("intent", Point::BeforeWrite, Fault::Torn),
        ("intent", Point::AfterWrite, Fault::Crash),
        ("intent", Point::AfterSync, Fault::Crash),
        ("result", Point::BeforeWrite, Fault::Crash),
        ("result", Point::BeforeWrite, Fault::Torn),
        ("result", Point::AfterWrite, Fault::Crash),
        ("result", Point::AfterSync, Fault::Crash),
    ];
    for (kind, point, fault) in points {
        let label = format!("{kind}/{point:?}/{fault:?}");
        let (scope, e) = created(b, "die")?;
        f.die_at(kind, point, fault);
        let died = b.submit(&e);
        check(!matches!(died, Err(BackendError::Refused(_))), || {
            format!("{label}: the prepare was refused: {died:?}")
        })?;
        check(!matches!(&died, Ok(op) if op.is_succeeded()), || {
            format!("{label}: the server should have died, got {died:?}")
        })?;
        f.restart()?;
        let after = b
            .submit(&e)
            .map_err(|x| format!("{label}: the retry after recovery: {x:?}"))?;
        let runs = f.effects(&e.request);
        check(runs <= 1, || {
            format!("{label}: the job was launched {runs} times")
        })?;
        check(after.is_succeeded() || after.is_unknown(), || {
            format!("{label}: the request is {after:?} after recovery")
        })?;
        check(!(after.is_succeeded() && runs == 0), || {
            format!("{label}: success reported and no job was ever launched")
        })?;
        f.restart()?;
        let later = b
            .submit(&e)
            .map_err(|x| format!("{label}: the retry after a second death: {x:?}"))?;
        check(later == after, || {
            format!("{label}: the answer moved from {after:?} to {later:?}")
        })?;
        check(f.effects(&e.request) == runs, || {
            format!("{label}: a later retry launched the job again")
        })?;
        let v = view(b, &scope).map_err(|x| format!("{label}: {x}"))?;
        check(v.generation == Generation::new(1), || {
            format!("{label}: the generation moved to {:?}", v.generation)
        })?;
    }
    Ok(())
}

/// The pid of the job's own process, found by its incarnation's cgroup and its command.
fn job_pid(inc: &IncarnationId) -> Option<i32> {
    let name = format!("inc-{inc}");
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
        .find(|pid| {
            let read = |f: &str| std::fs::read(format!("/proc/{pid}/{f}")).unwrap_or_default();
            String::from_utf8_lossy(&read("cgroup")).contains(&name)
                && read("cmdline").starts_with(b"sleep\0")
        })
}

/// A process this thread traces, with a stop at its exit. Killed, it stops on its way out: not yet a zombie, still in
/// `/proc` with its start time and its cgroup, until this thread lets it go. That is a job that is still exiting,
/// held for as long as the test needs.
struct Traced(i32);

impl Traced {
    fn seize(pid: i32) -> std::io::Result<Traced> {
        // SAFETY: PTRACE_SEIZE takes the options by value and no memory.
        let r = unsafe {
            libc::ptrace(
                libc::PTRACE_SEIZE,
                pid,
                0usize,
                libc::PTRACE_O_TRACEEXIT as usize,
            )
        };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Traced(pid))
    }
}

impl Drop for Traced {
    /// Let the process finish its exit, and reap it.
    fn drop(&mut self) {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < until {
            let mut status = 0;
            // SAFETY: waitpid on the pid this thread traces, into a local int.
            let r = unsafe { libc::waitpid(self.0, &mut status, libc::__WALL | libc::WNOHANG) };
            if r == -1 || (r == self.0 && !libc::WIFSTOPPED(status)) {
                return;
            }
            if r == self.0 {
                // SAFETY: continue our own stopped tracee, with no signal.
                unsafe { libc::ptrace(libc::PTRACE_CONT, self.0, 0usize, 0usize) };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A job that is still exiting when the next server reconciles ends with its server: it is never adopted, a new
/// exec on it is refused on `incarnation`, and that server records its end once it has gone. A server that
/// adopts it holds no
/// image pin for it, so the exec is refused as unsupported `image-admission` (feature
/// `grant-host-reference-run-diagnosable-and-stable`).
#[test]
fn a_job_still_exiting_at_restart_ends_with_its_server_and_is_never_adopted() {
    let what = "native job still exiting at restart";
    let Some(h) = start_with_images(what) else {
        return;
    };
    let (scope, prepare) = created_as(&h, "exiting", h.workload()).unwrap();
    assert!(h.submit(&prepare).unwrap().is_succeeded());
    let inc = view(&h, &scope).unwrap().incarnation.unwrap();
    let on = |body: Mutation| Envelope {
        incarnation: Some(inc.clone()),
        ..env(&prepare.session, &scope, Some(1), body)
    };
    assert!(h.submit(&on(Mutation::Activate)).unwrap().is_succeeded());
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let pid = loop {
        if let Some(p) = job_pid(&inc) {
            break p;
        }
        assert!(std::time::Instant::now() < until, "the job never ran sleep");
        std::thread::sleep(Duration::from_millis(20));
    };
    let exiting = Traced::seize(pid).expect("trace the job");

    h.restart().expect("restart");
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let state = state
        .rsplit_once(')')
        .and_then(|(_, r)| r.split_whitespace().next());
    assert!(
        !matches!(state, None | Some("Z" | "X")),
        "the old job's process is not held in its exit: {state:?}"
    );
    let recovered = h.server().server().recovery().clone();
    assert_eq!(recovered.adopted, vec![], "{recovered:?}");
    let v = view(&h, &scope).unwrap();
    assert_ne!(v.lifecycle, Lifecycle::Running, "{v:?}");
    let exec = h.submit(&on(Mutation::Exec {
        command: vec!["/bin/true".into()],
        limits: Limits::default(),
    }));
    match &exec {
        Err(BackendError::Refused(r)) => assert_eq!(r.field, "incarnation", "{r:?}"),
        other => panic!("an exec on the ended incarnation: {other:?}"),
    }

    // The held process keeps its cgroup occupied past the cleanup grace.
    let v = view(&h, &scope).unwrap();
    assert_eq!(v.lifecycle, Lifecycle::Uncertain, "{v:?}");

    // Once it has gone, the same server records the end: no further restart.
    drop(exiting);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    let v = loop {
        let v = view(&h, &scope).unwrap();
        if v.lifecycle != Lifecycle::Uncertain || std::time::Instant::now() >= until {
            break v;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(v.lifecycle, Lifecycle::Exited, "{v:?}");
    assert!(v.note.is_some(), "{v:?}");
    println!("ran: a job still exiting at restart ended with its server");
}

#[test]
fn a_restart_reopens_the_same_root_and_answers_from_the_journal() {
    let Some(h) = start("native restart on the same root") else {
        return;
    };
    let root = h.server().root().to_path_buf();
    let socket = h.server().socket().to_path_buf();
    let before_server = std::sync::Arc::as_ptr(&h.server().server()) as usize;

    let base = h.snapshot(&new_scope("head")).expect("snapshot").cursor;
    let s = session();
    let scope = new_scope("same-root");
    let create = env(&s, &scope, None, Mutation::Create { spec: service(&h) });
    let op = h.submit(&create).expect("create");
    assert!(op.is_succeeded(), "{op:?}");
    let v = view(&h, &scope).unwrap();
    let (first, gap) = drain(h.events(&scope, base).expect("events"));
    assert!(gap.is_none() && !first.is_empty(), "{gap:?} {first:?}");

    let interrupted = h.restart().expect("restart");
    assert!(
        interrupted.is_empty(),
        "nothing was in flight: {interrupted:?}"
    );
    assert_ne!(
        std::sync::Arc::as_ptr(&h.server().server()) as usize,
        before_server,
        "a restart opens a new server instance"
    );
    assert_eq!(h.server().root(), root, "the same root");
    assert_eq!(h.server().socket(), socket, "the same socket");
    assert!(
        root.join("state").is_dir(),
        "the state survived the restart"
    );

    assert_eq!(view(&h, &scope).unwrap(), v, "the service survived");
    assert_eq!(
        h.operation(&create.session, &create.request).unwrap(),
        op,
        "the stored operation survived"
    );
    assert_eq!(
        h.submit(&create).unwrap(),
        op,
        "a retry is answered from the journal"
    );
    let (again, gap) = drain(h.events(&scope, base).expect("events"));
    assert!(
        gap.is_none() && again == first,
        "the replay changed: {first:?} then {again:?}"
    );
    println!("ran: restart on the same root at {}", root.display());
}

#[test]
fn death_at_every_durable_boundary_of_a_prepare_recovers_with_at_most_one_launch() {
    let Some(h) = start("native death boundaries") else {
        return;
    };
    death_boundaries(&h, &h).unwrap();
    println!("ran: death at every durable boundary of a real prepare");
}

#[test]
fn an_interrupted_prepare_is_unknown_and_its_job_is_never_launched_again() {
    let Some(h) = start("native uncertain prepare") else {
        return;
    };
    let (_, e) = created(&h, "unk").unwrap();
    h.die_at("result", Point::BeforeWrite, Fault::Crash);
    let died = h.submit(&e);
    assert!(
        !matches!(died, Err(BackendError::Refused(_)))
            && !matches!(&died, Ok(op) if op.is_succeeded()),
        "the server should have died after the launch: {died:?}"
    );
    assert_eq!(
        h.effects(&e.request),
        1,
        "the job was launched before the death"
    );
    let interrupted = h.restart().unwrap();
    assert!(
        interrupted.contains(&e.request),
        "recovery lists the interrupted prepare: {interrupted:?}"
    );
    for round in 0..2 {
        let again = h.submit(&e).unwrap();
        assert!(again.is_unknown(), "round {round}: {again:?}");
        assert_eq!(h.effects(&e.request), 1, "round {round}: launched again");
        h.restart().unwrap();
    }
    // A new request on a new service launches once.
    let (_, fresh) = created(&h, "unk-fresh").unwrap();
    assert!(h.submit(&fresh).unwrap().is_succeeded());
    assert_eq!(h.effects(&fresh.request), 1);
    assert_eq!(h.effects(&e.request), 1);
}

#[test]
fn a_lost_reply_is_answered_from_the_journal_with_one_launch() {
    let Some(h) = start("native lost reply") else {
        return;
    };
    let (_, e) = created(&h, "lost").unwrap();
    h.lose_next_reply();
    let lost = h.submit(&e);
    assert!(
        matches!(lost, Err(BackendError::Backend(_))),
        "the reply is lost: {lost:?}"
    );
    assert_eq!(
        h.effects(&e.request),
        1,
        "the effect ran before the reply was lost"
    );
    let retry = h.submit(&e).unwrap();
    assert!(retry.is_succeeded(), "{retry:?}");
    assert_eq!(h.effects(&e.request), 1, "the retry launched nothing");
    assert_eq!(h.operation(&e.session, &e.request).unwrap(), retry);
}

#[test]
fn a_lower_event_retention_makes_an_old_cursor_an_explicit_gap() {
    let Some(h) = start("native event retention") else {
        return;
    };
    h.limit_event_retention(4).unwrap();
    let mut last = None;
    for _ in 0..6 {
        last = Some(created(&h, "gap").unwrap().0);
    }
    let scope = last.unwrap();
    let (events, gap) = drain(h.events(&scope, Cursor(0)).unwrap());
    assert!(
        events.is_empty(),
        "a gap delivered events before it: {events:?}"
    );
    let (rev, earliest) = gap.expect("an old cursor gets an explicit gap");
    assert!(
        earliest.0 > 1,
        "the gap names earliest cursor {}",
        earliest.0
    );
    let snap = h.snapshot(&scope).unwrap();
    assert!(snap.revision >= rev);
    let (none, gap) = drain(h.events(&scope, snap.cursor).unwrap());
    assert!(
        none.is_empty() && gap.is_none(),
        "resuming at the snapshot is clean"
    );
    h.limit_event_retention(fastenv::journal::DEFAULT_MAX_EVENTS)
        .unwrap();
}

/// The catalog cases that call `ctx.faults()`.
const FAULT_CASES: [&str; 8] = [
    "retry-identity-duplicate-returns-recorded-state",
    "retry-identity-changed-body-is-refused",
    "retry-lost-reply-repeats-no-effect",
    "retry-uncertain-exec-is-never-rerun",
    "recovery-death-at-every-durable-boundary",
    "scope-and-incarnation-targeting",
    "events-replay-across-restart",
    "events-retention-gap-is-explicit",
];

#[test]
fn the_faults_using_catalog_cases_reach_their_bodies_against_the_native_server() {
    let Some(h) = start("native faults catalog") else {
        return;
    };
    assert_eq!(
        h.adoption(),
        Err(NO_ADOPTION.to_owned()),
        "the Native provider declares that its jobs end with their server"
    );
    let report = run_profile(&h, "native-worker");
    assert!(report.validate().is_empty(), "{:?}", report.validate());
    assert!(
        report
            .method
            .iter()
            .any(|m| m.starts_with("faults: the journal's own")),
        "{:?}",
        report.method
    );
    for id in FAULT_CASES
        .iter()
        .chain(["activation-barrier-holds-application-code"].iter())
    {
        let Some(r) = report.result(id) else {
            continue;
        };
        println!("{id}: {:?}", r.outcome);
        assert!(
            !matches!(&r.outcome, Outcome::NotCovered { reason, .. } if reason.contains("cannot inject faults")),
            "{id} is still not covered for want of fault control: {:?}",
            r.outcome
        );
    }
    // Features `fastenv-native-fault-cases-at-grant-tier` and `fastenv-native-jobs-end-with-server`:
    // every faults-using case passes. The Native provider declares no adoption (owner decision of
    // 6 November 2026), so the four restart cases check that the running job ended with its server
    // in place of the adoption steps, and keep every assertion that does not need adoption.
    for id in PASS_AT_GRANT_TIER {
        let r = report.result(id).unwrap_or_else(|| panic!("{id} ran"));
        assert!(
            matches!(r.outcome, Outcome::Asserted { .. }),
            "{id} passes against the Native provider: {:?}",
            r.outcome
        );
    }
}

/// The faults-using cases that pass against the Native provider at grant tier.
const PASS_AT_GRANT_TIER: [&str; 10] = [
    "retry-identity-duplicate-returns-recorded-state",
    "retry-identity-changed-body-is-refused",
    "retry-lost-reply-repeats-no-effect",
    "scope-and-incarnation-targeting",
    "events-retention-gap-is-explicit",
    "activation-barrier-holds-application-code",
    // The four whose restart steps check the no-adoption guarantee.
    "retry-uncertain-exec-is-never-rerun",
    "recovery-death-at-every-durable-boundary",
    "events-replay-across-restart",
    "recovery-process-mount-pin-and-credential-inventories",
];

// ---- the defeat run ----------------------------------------------------------------------------

/// The harness's fault control with a restart that does nothing.
struct NoRestart<'a>(&'a NativeHarness);

impl FaultControl for NoRestart<'_> {
    fn effects(&self, request: &RequestId) -> usize {
        self.0.effects(request)
    }
    fn lose_next_reply(&self) {
        self.0.lose_next_reply()
    }
    fn die_at(&self, record_kind: &str, point: Point, fault: Fault) {
        self.0.die_at(record_kind, point, fault)
    }
    fn restart(&self) -> Result<Vec<RequestId>, String> {
        Ok(vec![])
    }
    fn limit_event_retention(&self, _: usize) -> Result<(), String> {
        Ok(())
    }
    fn adoption(&self) -> Result<(), String> {
        self.0.adoption()
    }
}

#[test]
fn defeat_a_fault_control_that_skips_the_restart_fails_the_death_boundary_case() {
    let Some(h) = start("native death boundaries defeat") else {
        return;
    };
    let err = death_boundaries(&h, &NoRestart(&h))
        .expect_err("a server left dead after a death cannot answer the retry");
    println!("defeat: {err}");
    assert!(err.starts_with("intent/BeforeWrite/Crash"), "{err}");
}

/// The Native harness's fault control with the restart taken out from the death-boundary case's
/// first death on: every earlier case restarts for real, so only that case meets a server left dead.
struct RestartUntilIntentDeath<'a> {
    h: &'a NativeHarness,
    armed: std::cell::Cell<bool>,
}

impl FaultControl for RestartUntilIntentDeath<'_> {
    fn effects(&self, request: &RequestId) -> usize {
        self.h.effects(request)
    }
    fn lose_next_reply(&self) {
        self.h.lose_next_reply()
    }
    fn die_at(&self, record_kind: &str, point: Point, fault: Fault) {
        if (record_kind, point, fault) == ("intent", Point::BeforeWrite, Fault::Crash) {
            self.armed.set(true);
        }
        self.h.die_at(record_kind, point, fault)
    }
    fn restart(&self) -> Result<Vec<RequestId>, String> {
        if self.armed.get() {
            return Ok(vec![]);
        }
        self.h.restart()
    }
    fn limit_event_retention(&self, n: usize) -> Result<(), String> {
        self.h.limit_event_retention(n)
    }
    fn adoption(&self) -> Result<(), String> {
        self.h.adoption()
    }
}

struct Unrestarted<'a>(&'a NativeHarness, RestartUntilIntentDeath<'a>);

impl Harness for Unrestarted<'_> {
    fn subject(&self) -> Subject {
        self.0.subject()
    }
    fn backend(&self) -> &dyn Backend {
        self.0.backend()
    }
    fn workload(&self) -> Workload {
        self.0.workload()
    }
    fn faults(&self) -> Option<&dyn FaultControl> {
        Some(&self.1)
    }
}

#[test]
fn defeat_a_fault_control_that_skips_the_restart_fails_the_catalog_death_boundary_case() {
    let Some(h) = start("native catalog death boundaries defeat") else {
        return;
    };
    let defeated = Unrestarted(
        &h,
        RestartUntilIntentDeath {
            h: &h,
            armed: std::cell::Cell::new(false),
        },
    );
    let report = run_profile(&defeated, "native-worker");
    let r = report
        .result("recovery-death-at-every-durable-boundary")
        .expect("the case ran");
    println!("defeat: {:?}", r.outcome);
    // The server is left dead after the first death: the retry is not answered, and the case
    // neither passes nor hides behind the missing adoption.
    assert!(
        matches!(
            &r.outcome,
            Outcome::Failed { .. } | Outcome::RefusedUnsupported { .. }
        ),
        "a server left dead after a death fails the case: {:?}",
        r.outcome
    );
    assert!(
        !matches!(&r.outcome, Outcome::NotCovered { .. }),
        "{:?}",
        r.outcome
    );
}

// ---- the defeat runs of the no-adoption guarantee (`fastenv-native-jobs-end-with-server`) -----

/// A Native harness with one defect added around the real server. Every request reaches the server;
/// the defect acts only on the scopes whose service ID starts with `prefix`.
struct Defective<'a> {
    h: &'a NativeHarness,
    defect: Defect,
    prefix: &'static str,
    /// The scopes the case under defeat created, with the session that created them.
    scopes: std::sync::Mutex<Vec<(SessionId, Scope)>>,
    /// The process the `LeaveAProcess` defect left in the ended incarnation's cgroup.
    left: std::sync::Mutex<Option<std::process::Child>>,
    /// Why the defect could not be applied, if it could not. The test fails on it, so a defeat
    /// never passes because its defect was never there.
    not_applied: std::sync::Mutex<Option<String>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Defect {
    /// After every restart the server relaunches each ended job of the case: it prepares and
    /// activates the service's generation again, a new incarnation.
    Relaunch,
    /// The provider declares adoption, and its jobs still end with their server.
    DeclareAdoption,
    /// After the restart a process is left in the cgroup of the incarnation that ended with its
    /// server, while the provider still declares no adoption.
    LeaveAProcess,
}

impl<'a> Defective<'a> {
    fn new(h: &'a NativeHarness, defect: Defect, prefix: &'static str) -> Defective<'a> {
        Defective {
            h,
            defect,
            prefix,
            scopes: Default::default(),
            left: Default::default(),
            not_applied: Default::default(),
        }
    }

    fn relaunch(&self, s: &SessionId, scope: &Scope) -> Result<(), String> {
        let v = view(self.h, scope)?;
        if !matches!(v.lifecycle, Lifecycle::Exited | Lifecycle::Failed) {
            return Ok(());
        }
        let gen = v.generation.map(|g| g.get());
        let op = self
            .h
            .submit(&env(s, scope, gen, Mutation::Prepare))
            .map_err(|e| format!("relaunch prepare: {e:?}"))?;
        if !op.is_succeeded() {
            return Err(format!("relaunch prepare: {op:?}"));
        }
        let inc = view(self.h, scope)?.incarnation;
        let mut activate = env(s, scope, gen, Mutation::Activate);
        activate.incarnation = inc;
        let op = self
            .h
            .submit(&activate)
            .map_err(|e| format!("relaunch activate: {e:?}"))?;
        if !op.is_succeeded() {
            return Err(format!("relaunch activate: {op:?}"));
        }
        Ok(())
    }

    /// Put a fresh `sleep` into `dir`, the cgroup the ended incarnation ran in, creating it again
    /// if recovery removed it.
    fn leave_a_process(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .map_err(|e| format!("spawn sleep: {e}"))?;
        let pid = child.id();
        *self.left.lock().unwrap() = Some(child);
        std::fs::write(dir.join("cgroup.procs"), pid.to_string())
            .map_err(|e| format!("move {pid} into {}: {e}", dir.display()))
    }

    fn stop_left(&self) {
        if let Some(mut c) = self.left.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn find_dir(root: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    let here = root.join(name);
    if here.is_dir() {
        return Some(here);
    }
    if depth == 0 {
        return None;
    }
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .find_map(|e| find_dir(&e.path(), name, depth - 1))
}

impl Backend for Defective<'_> {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.h.capabilities()
    }
    fn submit(&self, e: &Envelope) -> Result<Operation, BackendError> {
        if matches!(e.body, Mutation::Create { .. })
            && e.scope.service_id.as_str().starts_with(self.prefix)
        {
            self.scopes
                .lock()
                .unwrap()
                .push((e.session.clone(), e.scope.clone()));
        }
        self.h.submit(e)
    }
    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.h.operation(s, r)
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        self.h.snapshot(scope)
    }
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.h.events(scope, after)
    }
    fn logs(&self, inc: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        self.h.logs(inc, from)
    }
}

impl FaultControl for Defective<'_> {
    fn effects(&self, request: &RequestId) -> usize {
        self.h.effects(request)
    }
    fn lose_next_reply(&self) {
        self.h.lose_next_reply()
    }
    fn die_at(&self, record_kind: &str, point: Point, fault: Fault) {
        self.h.die_at(record_kind, point, fault)
    }
    fn restart(&self) -> Result<Vec<RequestId>, String> {
        let scopes = self.scopes.lock().unwrap().clone();
        // The incarnations of the case's scopes, read before the server dies.
        let before: Vec<Option<IncarnationId>> = scopes
            .iter()
            .map(|(_, sc)| view(self.h, sc).ok().and_then(|v| v.incarnation))
            .collect();
        // The cgroup of the case's last running incarnation, found while its job still runs.
        let dir = before.iter().flatten().last().map(|inc| {
            let name = format!("inc-{inc}");
            find_dir(self.h.server().cgroup(), &name, 3).ok_or_else(|| {
                format!(
                    "no cgroup {name} under {}",
                    self.h.server().cgroup().display()
                )
            })
        });
        let out = self.h.restart()?;
        let nothing_left_yet = self.left.lock().unwrap().is_none();
        let applied = match self.defect {
            Defect::DeclareAdoption => Ok(()),
            Defect::Relaunch => scopes.iter().try_for_each(|(s, sc)| self.relaunch(s, sc)),
            Defect::LeaveAProcess => match dir {
                Some(dir) if nothing_left_yet => dir.and_then(|d| self.leave_a_process(&d)),
                _ => Ok(()),
            },
        };
        if let Err(why) = applied {
            self.not_applied.lock().unwrap().get_or_insert(why);
        }
        Ok(out)
    }
    fn limit_event_retention(&self, n: usize) -> Result<(), String> {
        self.h.limit_event_retention(n)
    }
    fn adoption(&self) -> Result<(), String> {
        match self.defect {
            Defect::DeclareAdoption => Ok(()),
            _ => self.h.adoption(),
        }
    }
}

impl Harness for Defective<'_> {
    fn subject(&self) -> Subject {
        self.h.subject()
    }
    fn backend(&self) -> &dyn Backend {
        self
    }
    fn workload(&self) -> Workload {
        self.h.workload()
    }
    fn faults(&self) -> Option<&dyn FaultControl> {
        Some(self)
    }
}

/// Run the `native-worker` catalog through `d` and return `case`'s outcome.
fn defeated(d: &Defective, case: &str) -> Outcome {
    let report = run_profile(d, "native-worker");
    d.stop_left();
    if let Some(why) = d.not_applied.lock().unwrap().as_ref() {
        panic!("the defect was not applied, so this defeat proves nothing: {why}");
    }
    let r = report.result(case).expect("the case ran");
    println!("defeat {case}: {:?}", r.outcome);
    r.outcome.clone()
}

#[test]
fn defeat_a_server_that_relaunches_a_dead_job_after_restart_fails_the_death_boundary_case() {
    let Some(h) = start("native relaunch defeat") else {
        return;
    };
    let d = Defective::new(&h, Defect::Relaunch, "die-");
    let out = defeated(&d, "recovery-death-at-every-durable-boundary");
    assert!(
        !d.scopes.lock().unwrap().is_empty(),
        "the case created its scopes"
    );
    assert!(
        matches!(&out, Outcome::Failed { reason }
            if reason.contains("relaunched") || reason.contains("the incarnation changed")),
        "a relaunched job fails the case: {out:?}"
    );
}

#[test]
fn defeat_a_provider_that_declares_adoption_but_does_not_adopt_fails_the_uncertain_exec_case() {
    let Some(h) = start("native declared adoption defeat") else {
        return;
    };
    let d = Defective::new(&h, Defect::DeclareAdoption, "unk-");
    let out = defeated(&d, "retry-uncertain-exec-is-never-rerun");
    assert!(
        matches!(&out, Outcome::Failed { reason } if reason.contains("declares adoption")),
        "a declared adoption that does not hold fails the case: {out:?}"
    );
}

#[test]
fn defeat_a_provider_that_declares_no_adoption_but_leaves_a_process_fails_the_inventories_case() {
    let Some(h) = start("native leftover process defeat") else {
        return;
    };
    let d = Defective::new(&h, Defect::LeaveAProcess, "inv-restart-");
    let out = defeated(&d, "recovery-process-mount-pin-and-credential-inventories");
    assert!(
        !d.scopes.lock().unwrap().is_empty(),
        "the case created its scopes"
    );
    assert!(
        matches!(&out, Outcome::Failed { reason } if reason.contains("a process remains")
            && reason.contains("host io pressure at the failure")),
        "a process left behind fails the case, naming the io pressure: {out:?}"
    );
}

// ---- the check that no test here returns early without saying so -------------------------------

const SELF_CHECK: &str =
    "a_native_faults_test_whose_server_cannot_start_says_not_run_and_is_declared";

/// What breaks the rule for `names`: a test with no `not run:` line of its own in `said`, or with no
/// row in the not-run `list`.
fn silent_or_undeclared(names: &[&str], said: &str, list: &str) -> Vec<String> {
    let mut broken = Vec::new();
    for name in names {
        let line = format!("not run: {name}: ");
        if !said.lines().any(|l| l.starts_with(&line)) {
            broken.push(format!("{name} reported without printing `{line}`"));
        }
        let row = format!("crates/fastenv/tests/native_faults.rs::{name}\t");
        if !list.lines().any(|l| l.starts_with(&row)) {
            broken.push(format!("{name} has no row in ci/not-run-in-ci.tsv"));
        }
    }
    broken
}

/// Every other test of this file needs a throwaway server. This binary runs them all again with a
/// launcher that does not exist, so no server starts on any host, a grant host included.
#[test]
fn a_native_faults_test_whose_server_cannot_start_says_not_run_and_is_declared() {
    let exe = std::env::current_exe().expect("this test binary");
    let run = |args: &[&str]| {
        let out = std::process::Command::new(&exe)
            .args(args)
            .env_remove("FASTENV_HOST_GRANT")
            .env("FASTENV_THROWAWAY_NS", "/nonexistent/fastenv-ns")
            .output()
            .expect("run this test binary");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{args:?}: {stdout}\n{said}");
        (stdout, said)
    };
    let (listed, _) = run(&["--list", "--format", "terse"]);
    let names: Vec<&str> = listed
        .lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .filter(|n| *n != SELF_CHECK)
        .collect();
    assert!(
        !names.is_empty() && listed.contains(SELF_CHECK),
        "the listing: {listed}"
    );
    let (ran, said) = run(&["--exact", "--skip", SELF_CHECK]);
    assert!(
        ran.contains(&format!("{} passed; 0 failed; 0 ignored", names.len())),
        "not every listed test ran: {ran}"
    );
    let list = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../ci/not-run-in-ci.tsv");
    let list = std::fs::read_to_string(&list).expect("ci/not-run-in-ci.tsv");
    let broken = silent_or_undeclared(&names, &said, &list);
    assert!(broken.is_empty(), "{broken:#?}\n{said}");
    // The defeat: a test that says nothing and has no row is caught on both counts.
    let silent = silent_or_undeclared(&["a_silent_test"], &said, &list);
    assert_eq!(silent.len(), 2, "{silent:?}");
}
