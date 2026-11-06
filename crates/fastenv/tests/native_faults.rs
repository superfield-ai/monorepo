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
//! Where the host does not allow a throwaway server, each test prints `not run:` with the refusal.
//!
//! The defeat run. A fault control whose restart does nothing leaves the journal dead after an injected
//! death, and the death-boundary check fails. Evidence tier: grant evidence from an unprotected developer
//! host, advisory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use fastenv::backend::*;
use fastenv::conformance::native::{NativeHarness, NativeOptions, NO_ADOPTION};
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
    match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
            target_dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("fastenv-ns-build"),
        },
    }
}

fn start(what: &str) -> Option<NativeHarness> {
    let opts = NativeOptions {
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
    };
    match NativeHarness::start_with_faults(&opts) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: {what}: {e}");
            None
        }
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
    }
}

/// A created service and the `prepare` that launches its held job.
fn created(b: &dyn Backend, prefix: &str) -> Result<(Scope, Envelope), String> {
    let s = session();
    let scope = new_scope(prefix);
    let op = b
        .submit(&env(
            &s,
            &scope,
            None,
            Mutation::Create { spec: service(b) },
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
    // Feature `fastenv-native-fault-cases-at-grant-tier`: what passes, and what names the missing
    // adoption. A Native job dies with its server, so a step on the same incarnation after a
    // restart is not covered, never passed, and the report keeps what held before it.
    for id in PASS_AT_GRANT_TIER {
        let r = report.result(id).unwrap_or_else(|| panic!("{id} ran"));
        assert!(
            matches!(r.outcome, Outcome::Asserted { .. }),
            "{id} passes against the Native provider: {:?}",
            r.outcome
        );
    }
    for (id, held) in NEED_ADOPTION {
        let r = report.result(id).unwrap_or_else(|| panic!("{id} ran"));
        println!("{id}: {:?}", r.outcome);
        match &r.outcome {
            Outcome::NotCovered { reason, .. } => {
                assert!(reason.contains(NO_ADOPTION), "{id}: {reason}");
                assert!(reason.contains(held), "{id} keeps what held: {reason}");
            }
            other => panic!("{id} must be not covered for want of adoption: {other:?}"),
        }
    }
}

/// The faults-using cases that pass against the Native provider at grant tier.
const PASS_AT_GRANT_TIER: [&str; 6] = [
    "retry-identity-duplicate-returns-recorded-state",
    "retry-identity-changed-body-is-refused",
    "retry-lost-reply-repeats-no-effect",
    "scope-and-incarnation-targeting",
    "events-retention-gap-is-explicit",
    "activation-barrier-holds-application-code",
];

/// The cases whose later steps need a running job adopted across a restart, and what each asserted
/// before it reached them.
const NEED_ADOPTION: [(&str, &str); 4] = [
    (
        "retry-uncertain-exec-is-never-rerun",
        "answered unknown across two restarts and ran once",
    ),
    (
        "recovery-death-at-every-durable-boundary",
        "recovered with at most one run",
    ),
    (
        "events-replay-across-restart",
        "events before the restart replay unchanged after it",
    ),
    (
        "recovery-process-mount-pin-and-credential-inventories",
        "the inventories after a restart held",
    ),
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
        !matches!(&r.outcome, Outcome::NotCovered { reason, .. } if reason.contains(NO_ADOPTION)),
        "{:?}",
        r.outcome
    );
}
