//! The case catalog and the bodies of the cases that can run today.
//!
//! A row with `run: None` is a behavior the profile requires and no code can
//! test yet. It is reported `not covered`, with the plan feature that owns it.
//! It is never a pass and never a skip.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

use super::cases_identity::{authorization_principals, grant_isolation, image_admission_native};
use super::{CaseError, CaseKind, CaseSpec, Ctx, Gap, CORE_PROFILE};
use crate::backend::*;
use crate::journal::{fresh_uuid, Fault, Point};
use crate::recovery::observe_proc;

type R = Result<(), CaseError>;

#[path = "cases_limits.rs"]
mod cases_limits;
#[path = "cases_network.rs"]
mod network;
#[path = "cases_readiness.rs"]
mod readiness;

const EVERY: &[&str] = &[
    CORE_PROFILE,
    "native-worker",
    "native-agent-proxy",
    "native-service",
    "native-nested",
    "local-app",
    "ci-isolated",
];
const NOT_LOCAL: &[&str] = &[
    CORE_PROFILE,
    "native-worker",
    "native-agent-proxy",
    "native-service",
    "native-nested",
    "ci-isolated",
];
const NATIVE_AND_CI: &[&str] = &[
    "native-worker",
    "native-agent-proxy",
    "native-service",
    "native-nested",
    "ci-isolated",
];
/// The profiles that require a proven hard storage quota. `native-service` is not one: its canon asks
/// for persistent volume fencing only (05-providers.md, native-service row), and `quota.rs` refuses only
/// the hostile writers (`native-agent-proxy`, `ci-isolated`) without hard bounds. `native-worker` and
/// `native-nested` keep the requirement they had before the split, until their own features settle it.
/// See "Storage row split, reconciled 5 November 2026" in service-seam.md.
const HARD_QUOTA: &[&str] = &[
    "native-worker",
    "native-agent-proxy",
    "native-nested",
    "ci-isolated",
];

macro_rules! run {
    ($id:expr, $area:expr, $kind:expr, $profiles:expr, $needs:expr, $f:expr) => {
        CaseSpec {
            id: $id,
            area: $area,
            kind: $kind,
            profiles: $profiles,
            run: Some($f),
            needs_profile: $needs,
            gap: None,
        }
    };
}

macro_rules! gap {
    ($id:expr, $area:expr, $profiles:expr, $owner:expr, $reason:expr) => {
        CaseSpec {
            id: $id,
            area: $area,
            kind: CaseKind::Positive,
            profiles: $profiles,
            run: None,
            needs_profile: true,
            gap: Some(Gap {
                reason: $reason,
                owner: $owner,
            }),
        }
    };
}

/// Every case, in run order. The event-gap case is last because it lowers the
/// fixture's event retention.
pub static CATALOG: &[CaseSpec] = &[
    // Universal refusals. They pass separately from the positive cases.
    run!("adapter-contract-vectors", "Provider mapping", CaseKind::Refusal, EVERY, false, adapter_contract),
    run!("wire-refuses-unknown-fields-and-host-hooks", "Authorization", CaseKind::Refusal, EVERY, false, wire_refusals),
    run!("egress-collector-is-never-automatic", "Networking", CaseKind::Refusal, EVERY, false, egress_collector),
    run!("unproven-disk-bound-is-refused", "Limits", CaseKind::Refusal, EVERY, false, disk_unproven),
    // Behavior the provider must show.
    run!("retry-identity-duplicate-returns-recorded-state", "Retry", CaseKind::Positive, EVERY, true, retry_duplicate),
    run!("retry-identity-changed-body-is-refused", "Retry", CaseKind::Positive, EVERY, true, retry_changed_body),
    run!("retry-lost-reply-repeats-no-effect", "Effects", CaseKind::Positive, EVERY, true, lost_reply),
    run!("retry-uncertain-exec-is-never-rerun", "Retry", CaseKind::Positive, EVERY, true, uncertain_exec),
    run!("recovery-death-at-every-durable-boundary", "Recovery", CaseKind::Positive, EVERY, true, death_boundaries),
    run!("scope-and-incarnation-targeting", "Identity", CaseKind::Positive, EVERY, true, scope_targeting),
    run!("lifecycle-generations-and-incarnations", "Lifecycle", CaseKind::Positive, EVERY, true, lifecycle),
    run!("activation-barrier-holds-application-code", "Activation", CaseKind::Positive, NOT_LOCAL, true, activation_barrier),
    run!("host-process-identity-is-pinned", "Identity", CaseKind::Positive, EVERY, false, host_process_identity),
    run!("events-replay-across-restart", "Events/logs", CaseKind::Positive, EVERY, true, events_replay),
    // Plan: fastenv-defeat-run-i5
    // Status: the I-5 payload denials, the architecture branch, the ordinary-syscall case and the
    //         dropped-restriction defeat run are executed at fixture tier by `ns::i5_run`, and the
    //         grant-tier run is `tests/grant_host.rs`; their evidence contract is
    //         `conformance::acceptance::I5_DEFEAT_RUN`, unchanged.
    // Plan: fastenv-native-service-case-bodies-identity
    // Status: this row's body (`cases_identity.rs`) runs two grants' real jobs on one server and checks
    //         neither reads or changes the other's state and the jobs share no private namespace. It
    //         runs against the Native provider at grant tier; a harness with no second principal
    //         reports it not covered. The authorization row is the same feature's.
    run!("grant-isolation", "Identity", CaseKind::Positive, NATIVE_AND_CI, true, grant_isolation),
    run!("authorization-enrolled-principals", "Authorization", CaseKind::Positive, NATIVE_AND_CI, true, authorization_principals),
    run!("image-admission-at-the-backend", "Image admission", CaseKind::Positive, &["local-app"], true, image_admission),
    // Plan: fastenv-native-service-case-bodies-identity
    // Status: the body (`cases_identity.rs`) checks the gate's pinned-digest admission against the
    //         Native provider at grant tier. The server's own authorization needs an authorized
    //         registry descriptor socket; a server with none reports the case not covered by name.
    //         No CI backend is wired to an authorized registry cache.
    run!("image-admission-at-native-and-ci-backends", "Image admission", CaseKind::Positive, NATIVE_AND_CI, true, image_admission_native),
    // Plan: fastenv-native-service-case-bodies-network-and-volumes. Body in cases_network.rs.
    run!("networking-declared-paths-and-denials", "Networking", CaseKind::Positive, NATIVE_AND_CI, true, network::declared_paths_and_denials),
    // Plan: fastenv-native-foundation-conformance
    // Status: reassigned from the merged `fastenv-runtime-storage-quota` to the open integrator
    //         `fastenv-seam-services`. Every gap owner is held to `foundation::ACTIVE_OWNERS` by a test.
    // Plan: fastenv-native-service-profile-proven
    // Status: the former `storage-volumes-fencing-and-hard-quota` row, split on 5 November 2026.
    //         Fencing is required by every native profile and `ci-isolated`. Hard quota is not
    //         required by `native-service`. Hard quota stays not covered.
    // Plan: fastenv-native-service-case-bodies-network-and-volumes. Body in cases_network.rs.
    run!("storage-volumes-and-writer-fencing", "Storage", CaseKind::Positive, NATIVE_AND_CI, true, network::volumes_and_writer_fencing),
    gap!("storage-hard-quota", "Storage", HARD_QUOTA, "fastenv-seam-services",
        "no hard storage quota is proven for a job's persistent volumes, and no Native provider run on a protected grant host executes this case"),
    // Plan: fastenv-native-service-case-bodies-limits-and-inventories. Body and its not-covered reason: cases_limits.rs.
    run!("limits-oom-cpu-pids-and-observed-disk", "Limits", CaseKind::Positive, NATIVE_AND_CI, true, cases_limits::limits),
    // Plan: fastenv-runtime-watchdog
    // Status: the independent domain watchdog is implemented (`watchdog.rs`) and the behaviour this row
    //         describes is executed against real processes by `tests/runtime_watchdog.rs`. That run drives
    //         the version 1 server under the cgroup fixture, not a conformance provider, so the row stays
    //         open: no Native provider serves version 1 through this harness, and the Docker backend
    //         refuses `limits.wall_clock_secs` outright.
    gap!("deadline-survives-daemon-death", "Limits", &["native-worker", "ci-isolated"], "fastenv-seam-services",
        "the domain watchdog exists and is proven against real processes by crates/fastenv/tests/runtime_watchdog.rs, but no conformance provider enrolls a deadline with it: no Native provider serves version 1, and the Docker backend refuses limits.wall_clock_secs"),
    gap!("credentials-ccsd-activation-and-proxy-only", "Credentials", &["native-agent-proxy"], "fastenv-credential-activation",
        "credentials.mode ccsd-proxy is refused today and CCSD offers no workload lease, so activation binding and stale-liveness invalidation cannot be exercised"),
    gap!("logs-monitoring-and-redaction-order", "Events/logs", &["native-agent-proxy"], "fastenv-seam-services",
        "the line client has no streaming transport for logs and no raw-log monitor exists"),
    gap!("scheduling-fencing-reservations-and-drain", "Scheduling", &["native-worker"], "melt-scheduler",
        "controller fencing, capacity reservations and atomic worker drain are not implemented"),
    gap!("recursive-containment-and-non-escalation", "Identity", &["native-nested"], "ctl-nested-containers-via-fastenv",
        "native recursive containment hierarchy and independent non-escalation enforcement are not yet proven; sibling services with parent labels do not satisfy native nesting"),
    run!("readiness-health-and-ingress", "Lifecycle", CaseKind::Positive, &["native-service", "local-app"], true, readiness_and_ingress),
    run!("docker-provider-specific-signals", "Provider mapping", CaseKind::Positive, &["local-app"], true, docker_signals),
    gap!("ci-untrusted-job-confinement", "Networking", &["ci-isolated"], "ctl-ci-fastenv-backend",
        "ctl does not run on a fastenv backend, so untrusted-job confinement and honest exit evidence are not exercised"),
    // Plan: fastenv-native-service-case-bodies-limits-and-inventories. Body and its not-covered reason: cases_limits.rs.
    run!("recovery-process-mount-pin-and-credential-inventories", "Recovery", CaseKind::Positive, NATIVE_AND_CI, true, cases_limits::inventories),
    // Lowers the fixture's event retention, so it runs last.
    run!("events-retention-gap-is-explicit", "Events/logs", CaseKind::Positive, EVERY, true, events_gap),
];

// ---- helpers ----------------------------------------------------------------

fn uuid() -> String {
    fresh_uuid().expect("the kernel gives random bytes")
}

fn session() -> SessionId {
    SessionId::parse(&uuid()).unwrap()
}

fn new_scope(prefix: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse("conformance").unwrap(),
        service_id: ServiceId::parse(&format!("{prefix}-{}", &uuid()[..8])).unwrap(),
    }
}

fn env(
    s: &SessionId,
    scope: &Scope,
    gen: Option<u64>,
    inc: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: PROTOCOL_VERSION,
        session: s.clone(),
        request: RequestId::parse(&uuid()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

fn spec(ctx: &Ctx, cmd: &str) -> ServiceSpec {
    let c = &ctx.caps;
    let profile = if c.profiles.contains(&ctx.profile) {
        ctx.profile.clone()
    } else {
        c.profiles
            .first()
            .cloned()
            .unwrap_or_else(|| ctx.profile.clone())
    };
    // A provider that runs nothing takes the case's own name as the command. One
    // that runs real containers names a command that exists in its image, and the
    // name goes into the environment so each generation's spec still differs.
    let (command, env) = if ctx.workload.service.is_empty() {
        (vec![cmd.into()], Default::default())
    } else {
        (
            ctx.workload.service.clone(),
            [("CONFORMANCE_TAG".to_owned(), cmd.to_owned())].into(),
        )
    };
    ServiceSpec {
        image: ctx.workload.image.clone(),
        command,
        env,
        network: NetworkSpec::default(),
        // The workload's limits. A provider that declares no disk bound refuses
        // `limits.disk_bytes` by name, so the default never asks it of one.
        limits: Limits {
            disk_bytes: ctx.workload.limits.disk_bytes.filter(|_| c.disk.is_some()),
            ..ctx.workload.limits.clone()
        },
        tier: c.tiers.first().cloned().unwrap_or_else(|| "grant".into()),
        profile,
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

/// The exec the harness says succeeds in a running service.
fn exec_of(ctx: &Ctx) -> Mutation {
    Mutation::Exec {
        command: ctx.workload.exec.clone(),
        limits: Limits::default(),
    }
}

fn exec(cmd: &str) -> Mutation {
    Mutation::Exec {
        command: vec![cmd.into()],
        limits: Limits::default(),
    }
}

/// Submit and require a succeeded operation. A refusal is the case's outcome.
fn submit(ctx: &Ctx, e: &Envelope) -> Result<Operation, CaseError> {
    let op = ctx.backend.submit(e)?;
    ctx.check(op.is_succeeded(), || {
        format!("{} did not succeed: {:?}", e.body.op(), op.state)
    })?;
    Ok(op)
}

/// Submit and require a refusal. Returns it.
fn refused(ctx: &Ctx, e: &Envelope) -> Result<Refusal, CaseError> {
    match ctx.backend.submit(e) {
        Err(BackendError::Refused(r)) => {
            ctx.check(true, String::new)?;
            Ok(r)
        }
        other => Err(CaseError::Fail(format!(
            "{} should have been refused, got {other:?}",
            e.body.op()
        ))),
    }
}

fn view(ctx: &Ctx, scope: &Scope) -> Result<ServiceView, CaseError> {
    let snap = ctx.backend.snapshot(scope)?;
    snap.services
        .into_iter()
        .find(|v| &v.scope == scope)
        .ok_or_else(|| CaseError::Fail(format!("the snapshot has no service {scope:?}")))
}

struct Running {
    session: SessionId,
    scope: Scope,
    inc: IncarnationId,
}

/// create, prepare, activate: a running incarnation of generation 1.
fn start(ctx: &Ctx, prefix: &str) -> Result<Running, CaseError> {
    start_with(ctx, prefix, spec(ctx, "/bin/a"))
}

fn start_with(ctx: &Ctx, prefix: &str, service: ServiceSpec) -> Result<Running, CaseError> {
    let s = session();
    let scope = new_scope(prefix);
    submit(
        ctx,
        &env(&s, &scope, None, None, Mutation::Create { spec: service }),
    )?;
    submit(ctx, &env(&s, &scope, Some(1), None, Mutation::Prepare))?;
    let v = view(ctx, &scope)?;
    let inc = v
        .incarnation
        .ok_or_else(|| CaseError::Fail("prepare produced no incarnation".into()))?;
    ctx.check(v.lifecycle == Lifecycle::Prepared, || {
        format!("after prepare the service is {:?}", v.lifecycle)
    })?;
    submit(
        ctx,
        &env(&s, &scope, Some(1), Some(&inc), Mutation::Activate),
    )?;
    let v = view(ctx, &scope)?;
    ctx.check(v.lifecycle == Lifecycle::Running, || {
        format!("after activate the service is {:?}", v.lifecycle)
    })?;
    Ok(Running {
        session: s,
        scope,
        inc,
    })
}

/// The guarantee a provider that declares no adoption ([`super::FaultControl::adoption`] is `Err`)
/// gives for a job that was running when its server died, checked in place of the adoption steps.
/// Owner decision of 6 November 2026, "A job ends with its server" in `docs/service-seam.md`. After
/// the restarts the server names the same incarnation (never a relaunch), reads it ended with a
/// reason, refuses a new exec on it by `incarnation` and runs nothing, and its events since `base`
/// record its end exactly once, with no lifecycle move after the end.
fn ended_with_its_server(
    ctx: &Ctx,
    f: &dyn super::FaultControl,
    r: &Running,
    base: Cursor,
    label: &str,
) -> R {
    let v = view(ctx, &r.scope)?;
    ctx.check(v.incarnation.as_ref() == Some(&r.inc), || {
        format!(
            "{label}: after its server died the service names {:?}, not the incarnation {} that ended with it: the job was relaunched",
            v.incarnation, r.inc
        )
    })?;
    ctx.check(
        matches!(v.lifecycle, Lifecycle::Exited | Lifecycle::Failed),
        || {
            format!(
                "{label}: the incarnation that died with its server reads {:?}, not ended",
                v.lifecycle
            )
        },
    )?;
    ctx.check(
        v.note.as_deref().is_some_and(|n| !n.trim().is_empty()),
        || format!("{label}: the ended incarnation gives no reason: {v:?}"),
    )?;
    // Nothing more runs on it.
    let more = env(&r.session, &r.scope, None, Some(&r.inc), exec_of(ctx));
    let x = refused(ctx, &more)?;
    ctx.check(x.field == "incarnation", || {
        format!(
            "{label}: an exec on the ended incarnation was refused on {:?}",
            x.field
        )
    })?;
    ctx.check(f.effects(&more.request) == 0, || {
        format!("{label}: an exec on the ended incarnation ran")
    })?;
    // The events record the end once, and nothing moves the incarnation after it.
    let (events, gap) = drain(ctx.backend.events(&r.scope, base)?);
    ctx.check(gap.is_none(), || {
        format!("{label}: an unexpected gap {gap:?}")
    })?;
    let moves: Vec<&str> = events
        .iter()
        .filter(|e| e.kind == "lifecycle" && e.incarnation.as_ref() == Some(&r.inc))
        .filter_map(|e| e.data.get("to").and_then(Value::as_str))
        .collect();
    let ends = moves
        .iter()
        .filter(|m| matches!(**m, "exited" | "failed"))
        .count();
    ctx.check(ends == 1, || {
        format!("{label}: the events record the end {ends} times: {moves:?}")
    })?;
    ctx.check(
        moves
            .last()
            .is_some_and(|m| matches!(*m, "exited" | "failed")),
        || format!("{label}: the incarnation moved after its end: {moves:?}"),
    )
}

fn not_a_refusal(r: &Result<Operation, BackendError>) -> bool {
    !matches!(r, Err(BackendError::Refused(_)))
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
            // A byte-stream gap belongs to a log stream; an event stream
            // never carries one, so seeing it here is the end of this drain.
            Next::Item(StreamItem::LogGap { .. }) => break,
            Next::Idle | Next::End(_) => break,
        }
    }
    (events, gap)
}

// ---- universal refusals ------------------------------------------------------

fn adapter_contract(ctx: &Ctx) -> R {
    let results = run_adapter_contract(ctx.backend);
    ctx.check(results.len() >= 7, || {
        format!("only {} adapter vectors ran", results.len())
    })?;
    for (name, r) in results {
        ctx.check(r.is_ok(), || format!("vector {name}: {r:?}"))?;
    }
    Ok(())
}

fn wire_refusals(ctx: &Ctx) -> R {
    let base = |extra: Value| -> String {
        let mut v = json!({
            "protocol": 1,
            "session": uuid(),
            "request": uuid(),
            "scope": {"deployment_id": "conformance", "service_id": "wire"},
            "body": {"op": "prepare"}
        });
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            for (k, val) in e {
                o.insert(k.clone(), val.clone());
            }
        }
        v.to_string()
    };
    // The positive control: the unmodified line is accepted.
    ctx.check(decode_envelope(&base(json!({})), &[1]).is_ok(), || {
        "the control line was not accepted".into()
    })?;
    let create = |extra: Value| {
        let mut s = json!({
            "image": {"repository": "a/b", "digest": format!("sha256:{}", "a".repeat(64))},
            "command": ["/x"], "tier": "grant", "profile": "native-worker",
            "credentials": {"mode": "none"}
        });
        s.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        base(json!({"body": {"op": "create", "spec": s}}))
    };
    let lines = [
        ("principal_id", base(json!({"principal_id": "p"}))),
        ("tenant", base(json!({"tenant": "t"}))),
        (
            "host_command",
            base(
                json!({"body": {"op": "exec", "command": ["x"], "limits": {}, "host_command": "x"}}),
            ),
        ),
        ("post_exit hook", create(json!({"post_exit": ["x"]}))),
        ("host_path", create(json!({"host_path": "/etc"}))),
        ("uid", create(json!({"uid": 0}))),
    ];
    for (what, line) in lines {
        let r = decode_envelope(&line, &[1]);
        ctx.check(matches!(r, Err(BackendError::Refused(_))), || {
            format!("a request naming {what} was not refused: {r:?}")
        })?;
    }
    let r = decode_envelope(&base(json!({"protocol": 99})), &[1]);
    ctx.check(
        matches!(r, Err(BackendError::UnsupportedVersion { .. })),
        || format!("protocol 99 was not refused as unsupported: {r:?}"),
    )
}

/// The capability set with only the field under test left open.
fn open_caps(ctx: &Ctx) -> Capabilities {
    let mut c = ctx.caps.clone();
    if !c.operations.iter().any(|o| o == "create") {
        c.operations.push("create".into());
    }
    if c.tiers.is_empty() {
        c.tiers.push("grant".into());
    }
    if !c.profiles.contains(&ctx.profile) {
        c.profiles.push(ctx.profile.clone());
    }
    if c.credential_modes.is_empty() {
        c.credential_modes.push("none".into());
    }
    c
}

fn create_env(spec: ServiceSpec) -> Envelope {
    env(
        &session(),
        &new_scope("refusal"),
        None,
        None,
        Mutation::Create { spec },
    )
}

fn egress_collector(ctx: &Ctx) -> R {
    let mut c = open_caps(ctx);
    c.egress_endpoints.retain(|e| e != "collector");
    let mut s = spec(ctx, "/bin/a");
    s.tier = c.tiers[0].clone();
    s.profile = ctx.profile.clone();
    s.credentials.mode = c.credential_modes[0].clone();
    // Positive control: with no egress at all the same spec is admitted.
    ctx.check(c.admit(&create_env(s.clone())).is_ok(), || {
        "the control spec was refused".into()
    })?;
    s.network.egress = vec!["collector".into()];
    let r = c.admit(&create_env(s.clone()));
    ctx.check(
        matches!(&r, Err(x) if x.field == "network.egress" && x.missing_capability.as_deref() == Some("egress:collector")),
        || format!("an ungranted collector was not refused by name: {r:?}"),
    )?;
    // The provider itself must refuse it too, whatever field it names first.
    let remote = ctx.backend.submit(&create_env(s));
    ctx.check(matches!(remote, Err(BackendError::Refused(_))), || {
        format!("the provider accepted an ungranted collector: {remote:?}")
    })
}

fn disk_unproven(ctx: &Ctx) -> R {
    let mut c = open_caps(ctx);
    let mut s = spec(ctx, "/bin/a");
    s.tier = c.tiers[0].clone();
    s.profile = ctx.profile.clone();
    s.credentials.mode = c.credential_modes[0].clone();
    s.limits.disk_bytes = Some(1 << 30);
    c.disk = Some(DiskBound::Observed);
    ctx.check(c.admit(&create_env(s.clone())).is_ok(), || {
        "the control spec with an observed bound was refused".into()
    })?;
    c.disk = None;
    let r = c.admit(&create_env(s.clone()));
    ctx.check(
        matches!(&r, Err(x) if x.field == "limits.disk_bytes" && x.missing_capability.as_deref() == Some("disk")),
        || format!("an unproven disk bound was not refused by name: {r:?}"),
    )?;
    if ctx.caps.disk.is_none() {
        let remote = ctx.backend.submit(&create_env(s));
        ctx.check(matches!(remote, Err(BackendError::Refused(_))), || {
            format!("the provider accepted a disk bound it does not declare: {remote:?}")
        })?;
    }
    Ok(())
}

// ---- retry identity -----------------------------------------------------------

fn retry_duplicate(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let f = ctx.faults()?;
    let r = start(ctx, "dup")?;
    let e = env(&r.session, &r.scope, Some(1), Some(&r.inc), exec_of(ctx));
    let first = submit(ctx, &e)?;
    let again = ctx.backend.submit(&e)?;
    ctx.check(first == again, || {
        format!("a repeat returned {again:?}, not the stored {first:?}")
    })?;
    ctx.check(f.effects(&e.request) == 1, || {
        format!("the effect ran {} times", f.effects(&e.request))
    })?;
    let asked = ctx.backend.operation(&e.session, &e.request)?;
    ctx.check(asked == first, || {
        format!("operation() returned {asked:?}, not {first:?}")
    })
}

fn retry_changed_body(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let f = ctx.faults()?;
    let r = start(ctx, "chg")?;
    let e = env(&r.session, &r.scope, Some(1), Some(&r.inc), exec_of(ctx));
    let first = submit(ctx, &e)?;
    let mut changed = e.clone();
    changed.body = exec("something-else");
    let refusal = refused(ctx, &changed)?;
    ctx.check(refusal.field == "request", || {
        format!("the changed body was refused on {:?}", refusal.field)
    })?;
    ctx.check(f.effects(&e.request) == 1, || {
        format!("the effect ran {} times", f.effects(&e.request))
    })?;
    let asked = ctx.backend.operation(&e.session, &e.request)?;
    ctx.check(asked == first, || "the stored operation changed".into())
}

fn lost_reply(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let f = ctx.faults()?;
    let r = start(ctx, "lost")?;
    let e = env(&r.session, &r.scope, Some(1), Some(&r.inc), exec_of(ctx));
    f.lose_next_reply();
    let lost = ctx.backend.submit(&e);
    ctx.check(
        not_a_refusal(&lost) && !matches!(&lost, Ok(op) if op.is_succeeded()),
        || format!("the reply should be lost, got {lost:?}"),
    )?;
    ctx.check(f.effects(&e.request) == 1, || {
        format!(
            "the effect ran {} times before the retry",
            f.effects(&e.request)
        )
    })?;
    let retry = ctx.backend.submit(&e)?;
    ctx.check(retry.is_succeeded() || retry.is_unknown(), || {
        format!("the retry answered {retry:?}")
    })?;
    ctx.check(f.effects(&e.request) == 1, || {
        format!(
            "the retry repeated the effect ({} runs)",
            f.effects(&e.request)
        )
    })
}

fn uncertain_exec(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let f = ctx.faults()?;
    let base = ctx.backend.snapshot(&new_scope("head"))?.cursor;
    let r = start(ctx, "unk")?;
    let e = env(&r.session, &r.scope, Some(1), Some(&r.inc), exec_of(ctx));
    // The effect runs and the daemon dies before the result is durable.
    f.die_at("result", Point::BeforeWrite, Fault::Crash);
    let died = ctx.backend.submit(&e);
    ctx.check(
        not_a_refusal(&died) && !matches!(&died, Ok(op) if op.is_succeeded()),
        || format!("the daemon should have died, got {died:?}"),
    )?;
    ctx.check(f.effects(&e.request) == 1, || {
        "the effect did not run".into()
    })?;
    let interrupted = f.restart().map_err(CaseError::Fail)?;
    ctx.check(interrupted.contains(&e.request), || {
        format!("recovery did not list the interrupted request: {interrupted:?}")
    })?;
    for round in 0..2 {
        let again = ctx.backend.submit(&e)?;
        ctx.check(again.is_unknown(), || {
            format!("round {round}: the interrupted exec is {again:?}, not unknown")
        })?;
        ctx.check(f.effects(&e.request) == 1, || {
            format!("round {round}: the exec ran again")
        })?;
        f.restart().map_err(CaseError::Fail)?;
    }
    // A provider that adopts no job: the incarnation ended with the server the exec died with, and a
    // new request ID runs nothing on it.
    if f.adoption().is_err() {
        ended_with_its_server(ctx, f, &r, base, "the uncertain exec's incarnation")?;
        return ctx.check(f.effects(&e.request) == 1, || {
            "the interrupted exec ran again after its incarnation ended".into()
        });
    }
    // A new effect needs a new request ID, and it runs once. It runs on the same incarnation, which
    // a provider that declares adoption kept running across the restarts.
    let fresh = env(&r.session, &r.scope, Some(1), Some(&r.inc), exec_of(ctx));
    match ctx.backend.submit(&fresh) {
        Err(BackendError::Refused(x)) => {
            return Err(CaseError::Fail(format!(
                "the provider declares adoption, yet a new exec on the incarnation was refused after the restarts: {} ({})",
                x.field, x.reason
            )))
        }
        other => {
            let op = other?;
            ctx.check(op.is_succeeded(), || {
                format!("exec did not succeed: {:?}", op.state)
            })?;
        }
    }
    ctx.check(
        f.effects(&fresh.request) == 1 && f.effects(&e.request) == 1,
        || "a new request ID did not run once beside the unknown one".into(),
    )
}

fn death_boundaries(ctx: &Ctx) -> R {
    ctx.require_exec()?;
    let f = ctx.faults()?;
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
    // A provider that adopts no job ends each incarnation with the server that died at the boundary:
    // a retry that must run the exec anew is refused on `incarnation` and runs nothing, and every
    // boundary's incarnation reads ended once, never relaunched.
    let ends_with_server = f.adoption().is_err();
    for (kind, point, fault) in points {
        let label = format!("{kind}/{point:?}/{fault:?}");
        let base = ctx.backend.snapshot(&new_scope("head"))?.cursor;
        let r = start(ctx, "die")?;
        let e = env(&r.session, &r.scope, Some(1), Some(&r.inc), exec_of(ctx));
        f.die_at(kind, point, fault);
        let died = ctx.backend.submit(&e);
        ctx.check(not_a_refusal(&died), || {
            format!("{label}: the request was refused: {died:?}")
        })?;
        f.restart().map_err(CaseError::Fail)?;
        let after = match ctx.backend.submit(&e) {
            Err(BackendError::Refused(x)) if x.field == "incarnation" && ends_with_server => {
                ctx.check(f.effects(&e.request) == 0, || {
                    format!("{label}: the retry was refused, yet the effect ran")
                })?;
                // The refusal stays what it is across another death, and still runs nothing.
                f.restart().map_err(CaseError::Fail)?;
                let later = refused(ctx, &e)?;
                ctx.check(later.field == "incarnation", || {
                    format!(
                        "{label}: after a second death the retry was refused on {:?}",
                        later.field
                    )
                })?;
                ctx.check(f.effects(&e.request) == 0, || {
                    format!("{label}: a later retry ran the effect")
                })?;
                ended_with_its_server(ctx, f, &r, base, &label)?;
                continue;
            }
            other => other?,
        };
        let runs = f.effects(&e.request);
        ctx.check(runs <= 1, || {
            format!("{label}: the effect ran {runs} times")
        })?;
        ctx.check(after.is_succeeded() || after.is_unknown(), || {
            format!("{label}: the request is {after:?} after recovery")
        })?;
        ctx.check(!(after.is_succeeded() && runs == 0), || {
            format!("{label}: success reported and the effect never ran")
        })?;
        // The recovered request stays what it is across another death.
        f.restart().map_err(CaseError::Fail)?;
        let later = ctx.backend.submit(&e)?;
        ctx.check(later == after, || {
            format!("{label}: the answer moved from {after:?} to {later:?}")
        })?;
        ctx.check(f.effects(&e.request) == runs, || {
            format!("{label}: a later retry ran the effect")
        })?;
        // No second incarnation appeared, and the first is the one named.
        let v = view(ctx, &r.scope)?;
        ctx.check(v.incarnation.as_ref() == Some(&r.inc), || {
            format!("{label}: the incarnation changed to {:?}", v.incarnation)
        })?;
        if ends_with_server {
            ended_with_its_server(ctx, f, &r, base, &label)?;
        }
    }
    Ok(())
}

// ---- identity, lifecycle, activation -------------------------------------------

fn scope_targeting(ctx: &Ctx) -> R {
    let f = ctx.faults()?;
    let a = start(ctx, "scopea")?;
    let b = start(ctx, "scopeb")?;
    // A's incarnation named in B's scope.
    let foreign = env(
        &b.session,
        &b.scope,
        None,
        Some(&a.inc),
        Mutation::Stop { grace_secs: 1 },
    );
    let x = refused(ctx, &foreign)?;
    ctx.check(x.field == "incarnation", || {
        format!("refused on {:?}", x.field)
    })?;
    // An incarnation that never existed.
    let ghost = IncarnationId::parse(&uuid()).unwrap();
    let x = refused(
        ctx,
        &env(&a.session, &a.scope, None, Some(&ghost), exec_of(ctx)),
    )?;
    ctx.check(x.field == "incarnation", || {
        format!("refused on {:?}", x.field)
    })?;
    // A stale generation cannot prepare after a replace.
    submit(
        ctx,
        &env(
            &a.session,
            &a.scope,
            Some(1),
            None,
            Mutation::Replace {
                spec: spec(ctx, "/bin/b"),
            },
        ),
    )?;
    ctx.check(
        view(ctx, &a.scope)?.generation == Generation::new(2),
        || "replace did not reach generation 2".into(),
    )?;
    let x = refused(
        ctx,
        &env(&a.session, &a.scope, Some(1), None, Mutation::Prepare),
    )?;
    ctx.check(x.field == "expected_generation", || {
        format!("refused on {:?}", x.field)
    })?;
    // Nothing the refusals touched changed B, and no exec ran.
    ctx.check(view(ctx, &b.scope)?.lifecycle == Lifecycle::Running, || {
        "a refused stop changed the other scope".into()
    })?;
    let marker = env(&a.session, &a.scope, Some(1), Some(&ghost), exec_of(ctx));
    let _ = ctx.backend.submit(&marker);
    ctx.check(f.effects(&marker.request) == 0, || {
        "a refused exec ran".into()
    })
}

fn lifecycle(ctx: &Ctx) -> R {
    let s = session();
    let scope = new_scope("life");
    submit(
        ctx,
        &env(
            &s,
            &scope,
            None,
            None,
            Mutation::Create {
                spec: spec(ctx, "/bin/a"),
            },
        ),
    )?;
    ctx.check(view(ctx, &scope)?.generation == Generation::new(1), || {
        "create did not make generation 1".into()
    })?;
    // The scope has no incarnation yet. A same-owner create adopts the empty scope and advances the
    // generation instead of refusing it.
    submit(
        ctx,
        &env(
            &s,
            &scope,
            None,
            None,
            Mutation::Create {
                spec: spec(ctx, "/bin/a2"),
            },
        ),
    )?;
    ctx.check(view(ctx, &scope)?.generation == Generation::new(2), || {
        "adopting an empty scope did not make generation 2".into()
    })?;
    submit(ctx, &env(&s, &scope, Some(2), None, Mutation::Prepare))?;
    let inc1 = view(ctx, &scope)?.incarnation.expect("prepared");
    // Create is refused once the scope is occupied by a live incarnation.
    let x = refused(
        ctx,
        &env(
            &s,
            &scope,
            None,
            None,
            Mutation::Create {
                spec: spec(ctx, "/bin/a"),
            },
        ),
    )?;
    ctx.check(x.field == "scope", || {
        format!("create after prepare was refused on {:?}", x.field)
    })?;
    submit(
        ctx,
        &env(&s, &scope, Some(2), Some(&inc1), Mutation::Activate),
    )?;
    submit(
        ctx,
        &env(
            &s,
            &scope,
            Some(2),
            None,
            Mutation::Replace {
                spec: spec(ctx, "/bin/b"),
            },
        ),
    )?;
    let v = view(ctx, &scope)?;
    ctx.check(v.generation == Generation::new(3), || {
        "replace did not reach generation 3".into()
    })?;
    ctx.check(
        v.incarnation.as_ref() == Some(&inc1) && v.lifecycle == Lifecycle::Running,
        || "replace changed the running incarnation".into(),
    )?;
    let x = refused(
        ctx,
        &env(
            &s,
            &scope,
            Some(2),
            None,
            Mutation::Replace {
                spec: spec(ctx, "/bin/c"),
            },
        ),
    )?;
    ctx.check(x.field == "expected_generation", || {
        format!("refused on {:?}", x.field)
    })?;
    submit(ctx, &env(&s, &scope, Some(3), None, Mutation::Prepare))?;
    let inc2 = view(ctx, &scope)?.incarnation.expect("prepared");
    ctx.check(inc2 != inc1, || "an incarnation ID was reused".into())?;
    let x = refused(ctx, &env(&s, &scope, Some(3), None, Mutation::Prepare))?;
    ctx.check(x.field == "incarnation", || {
        format!("a second live prepare was refused on {:?}", x.field)
    })?;
    submit(
        ctx,
        &env(
            &s,
            &scope,
            None,
            Some(&inc1),
            Mutation::Stop { grace_secs: 1 },
        ),
    )?;
    let x = refused(
        ctx,
        &env(
            &s,
            &scope,
            None,
            Some(&inc1),
            Mutation::Stop { grace_secs: 1 },
        ),
    )?;
    ctx.check(x.field == "incarnation", || {
        format!(
            "a stop of an exited incarnation was refused on {:?}",
            x.field
        )
    })?;
    submit(ctx, &env(&s, &scope, None, Some(&inc1), Mutation::Remove))?;
    let v = view(ctx, &scope)?;
    ctx.check(
        v.incarnation.as_ref() == Some(&inc2) && v.lifecycle == Lifecycle::Prepared,
        || format!("after removing the old one the service is {v:?}"),
    )
}

fn activation_barrier(ctx: &Ctx) -> R {
    let f = ctx.faults()?;
    // Prepared, not activated: application code does not run.
    let s = session();
    let scope = new_scope("barrier");
    submit(
        ctx,
        &env(
            &s,
            &scope,
            None,
            None,
            Mutation::Create {
                spec: spec(ctx, "/bin/a"),
            },
        ),
    )?;
    submit(ctx, &env(&s, &scope, Some(1), None, Mutation::Prepare))?;
    let inc = view(ctx, &scope)?.incarnation.expect("prepared");
    let early = env(&s, &scope, Some(1), Some(&inc), exec_of(ctx));
    let x = refused(ctx, &early)?;
    ctx.check(x.field == "incarnation", || {
        format!("refused on {:?}", x.field)
    })?;
    ctx.check(f.effects(&early.request) == 0, || {
        "code ran before activation".into()
    })?;

    // The daemon dies before the identity is durable: the barrier cannot open.
    let scope = new_scope("barrier2");
    submit(
        ctx,
        &env(
            &s,
            &scope,
            None,
            None,
            Mutation::Create {
                spec: spec(ctx, "/bin/a"),
            },
        ),
    )?;
    f.die_at("identity", Point::BeforeWrite, Fault::Crash);
    let died = ctx
        .backend
        .submit(&env(&s, &scope, Some(1), None, Mutation::Prepare));
    ctx.check(not_a_refusal(&died), || {
        format!("prepare was refused: {died:?}")
    })?;
    f.restart().map_err(CaseError::Fail)?;
    let v = view(ctx, &scope)?;
    let inc = v
        .incarnation
        .ok_or_else(|| CaseError::Fail("the half-prepared incarnation is not listed".into()))?;
    ctx.check(
        v.lifecycle != Lifecycle::Running && v.lifecycle != Lifecycle::Prepared,
        || format!("a process with no durable identity is {:?}", v.lifecycle),
    )?;
    let x = refused(
        ctx,
        &env(&s, &scope, Some(1), Some(&inc), Mutation::Activate),
    )?;
    ctx.check(x.field == "incarnation", || {
        format!("activate was refused on {:?}", x.field)
    })?;
    let late = env(&s, &scope, Some(1), Some(&inc), exec_of(ctx));
    refused(ctx, &late)?;
    ctx.check(f.effects(&late.request) == 0, || {
        "code ran with no durable identity".into()
    })
}

fn host_process_identity(ctx: &Ctx) -> R {
    if std::fs::read_to_string(ctx.proc_root.join("self/stat")).is_err() {
        return Err(CaseError::Skip(format!(
            "{} is unreadable, so a process cannot be pinned by start time",
            ctx.proc_root.display()
        )));
    }
    let spawn = || {
        Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };
    let mut a = match spawn() {
        Ok(c) => c,
        Err(e) => {
            return Err(CaseError::Skip(format!(
                "cannot start a child process: {e}"
            )))
        }
    };
    let mut b = spawn().map_err(|e| CaseError::Fail(e.to_string()))?;
    let result = (|| -> R {
        let seen = |pid: u32| {
            observe_proc(&ctx.proc_root, pid)
                .map_err(|e| CaseError::Fail(format!("observe {pid}: {e}")))
        };
        let oa =
            seen(a.id())?.ok_or_else(|| CaseError::Fail("a live child is not observed".into()))?;
        let ob =
            seen(b.id())?.ok_or_else(|| CaseError::Fail("a live child is not observed".into()))?;
        ctx.check(oa.start_time > 0 && ob.start_time > 0, || {
            "a start time is zero".into()
        })?;
        ctx.check(a.id() != b.id(), || "two live children share a pid".into())?;
        ctx.check(seen(a.id())? == Some(oa.clone()), || {
            "the identity of one process changed between reads".into()
        })?;
        ctx.check(seen(std::process::id())?.is_some(), || {
            "the calling process is not observed".into()
        })?;
        a.kill().map_err(|e| CaseError::Fail(e.to_string()))?;
        a.wait().map_err(|e| CaseError::Fail(e.to_string()))?;
        ctx.check(seen(a.id())?.is_none(), || {
            "a reaped process is still observed as live".into()
        })?;
        ctx.check(seen(b.id())?.is_some(), || {
            "killing one child hid the other".into()
        })
    })();
    let _ = a.kill();
    let _ = a.wait();
    let _ = b.kill();
    let _ = b.wait();
    result
}

// ---- container provider signals -------------------------------------------------

/// What only a container provider can show: its capability report claims nothing
/// the engine does not give, every unsupported request is refused by name, the
/// container behind an incarnation is bound by its immutable ID and controlled
/// labels, and a lookalike made by another user of the engine is never adopted.
fn docker_signals(ctx: &Ctx) -> R {
    use super::Lookalike;
    let sig = ctx.signals()?;
    let f = ctx.faults()?;
    let c = &ctx.caps;

    // The report claims no isolation, quota, endpoint or binding it cannot enforce.
    ctx.check(
        !ctx.method
            .iter()
            .any(|m| m.contains("RefusedMountAsSupported")),
        || "a refused mount was counted as supported".into(),
    )?;
    ctx.check(c.egress_endpoints.is_empty(), || {
        format!(
            "the provider declares egress endpoints {:?}; ordinary bridge membership restricts traffic to no endpoint",
            c.egress_endpoints
        )
    })?;
    ctx.check(c.disk.is_none(), || {
        "a hard or observed disk bound is declared".into()
    })?;
    ctx.check(
        !c.credential_modes.iter().any(|m| m == "ccsd-proxy"),
        || "pre-exec CCSD binding is declared; host uid metadata does not establish it".into(),
    )?;
    ctx.check(!c.operations.iter().any(|o| o == "pull"), || {
        "pull is declared, but no image admission is wired to it".into()
    })?;

    // Each unsupported request is refused by name before any side effect.
    let ask = |field: &str, missing: Option<&str>, change: &dyn Fn(&mut ServiceSpec)| -> R {
        let mut s = spec(ctx, "/bin/a");
        change(&mut s);
        let x = refused(ctx, &create_env(s))?;
        ctx.check(x.field == field, || {
            format!("expected a refusal of {field}, got {x}")
        })?;
        ctx.check(x.missing_capability.as_deref() == missing, || {
            format!("{field} was refused without naming {missing:?}: {x}")
        })
    };
    ask("credentials.mode", Some("credentials:ccsd-proxy"), &|s| {
        s.credentials.mode = "ccsd-proxy".into()
    })?;
    ask("network.egress", Some("egress:collector"), &|s| {
        s.network.egress = vec!["collector".into()]
    })?;
    ask("network.ingress", Some("ingress"), &|s| {
        s.network.ingress = vec!["web".into()]
    })?;
    ask("network.ingress", Some("ingress"), &|s| {
        s.network.ingress = vec!["0.0.0.0:8080:8080".into()]
    })?;
    ask("limits.disk_bytes", Some("disk"), &|s| {
        s.limits.disk_bytes = Some(1 << 30)
    })?;
    ask("limits.wall_clock_secs", Some("deadline"), &|s| {
        s.limits.wall_clock_secs = Some(60)
    })?;
    // SCOUT(fastenv-one-verb-reader-for-gate-and-server) TEST: pull leaves the gate table; this case
    // expects the server's op:pull refusal, so expect the gate's operation-not-granted refusal on the
    // native provider or send the pull another way.
    let pull = Envelope {
        body: Mutation::Pull {
            image: ctx.workload.image.clone(),
        },
        incarnation: None,
        ..env(
            &session(),
            &new_scope("pull"),
            None,
            None,
            Mutation::Prepare,
        )
    };
    let x = refused(ctx, &pull)?;
    ctx.check(
        x.field == "op" && x.missing_capability.as_deref() == Some("op:pull"),
        || format!("pull was refused as {x}"),
    )?;

    // A limited service: the engine applied the limits, and has no route, no
    // privilege, no bind and no added capability.
    let mut limited = spec(ctx, "/bin/a");
    limited.limits = Limits {
        memory_bytes: Some(64 << 20),
        cpus: Some(0.5),
        pids: Some(64),
        ..Limits::default()
    };
    let r = start_with(ctx, "sig", limited)?;
    let facts = sig.facts(&r.inc).map_err(CaseError::Fail)?.ok_or_else(|| {
        CaseError::Fail("the engine has no container for the running incarnation".into())
    })?;
    ctx.check(
        facts.id.len() == 64 && facts.id.bytes().all(|b| b.is_ascii_hexdigit()),
        || {
            format!(
                "the bound ID {:?} is not an immutable container ID",
                facts.id
            )
        },
    )?;
    ctx.check(facts.running, || {
        "the engine does not show the container running".into()
    })?;
    let label = |k: &str| facts.labels.get(k).cloned().unwrap_or_default();
    ctx.check(label("fastenv.incarnation") == r.inc.as_str(), || {
        "the incarnation label is not the incarnation".into()
    })?;
    ctx.check(
        label("fastenv.deployment") == r.scope.deployment_id.as_str()
            && label("fastenv.service") == r.scope.service_id.as_str()
            && label("fastenv.generation") == "1",
        || format!("the scope labels are {:?}", facts.labels),
    )?;
    ctx.check(
        !label("fastenv.owner").is_empty() && !label("fastenv.request").is_empty(),
        || "the owner or the operation label is missing".into(),
    )?;
    ctx.check(facts.network_mode == "none", || {
        format!(
            "a service with no egress has network mode {:?}",
            facts.network_mode
        )
    })?;
    ctx.check(
        !facts.privileged && facts.binds.is_empty() && facts.cap_add.is_empty(),
        || {
            "the container carries a privilege, a bind or an added capability nobody requested"
                .into()
        },
    )?;
    ctx.check(facts.memory_bytes == 64 << 20, || {
        format!("the engine applied memory {}", facts.memory_bytes)
    })?;
    ctx.check(facts.nano_cpus == 500_000_000, || {
        format!("the engine applied {} nano cpus", facts.nano_cpus)
    })?;
    ctx.check(facts.pids_limit == 64, || {
        format!("the engine applied pids {}", facts.pids_limit)
    })?;
    ctx.check(
        view(ctx, &r.scope)?
            .note
            .is_some_and(|n| n.contains(&facts.id)),
        || "the snapshot does not name the immutable container ID".into(),
    )?;

    // Another user of the engine plants lookalikes. A restart must not adopt them.
    let copied = sig
        .plant_lookalike(&r.inc, Lookalike::CopiedLabels)
        .map_err(CaseError::Fail)?;
    let named = sig
        .plant_lookalike(&r.inc, Lookalike::NameOnly)
        .map_err(CaseError::Fail)?;
    f.restart().map_err(CaseError::Fail)?;
    let after = sig.facts(&r.inc).map_err(CaseError::Fail)?.ok_or_else(|| {
        CaseError::Fail("the container is no longer bound after a restart".into())
    })?;
    ctx.check(after.id == facts.id, || {
        format!(
            "after a restart the incarnation is bound to {}, not {}",
            after.id, facts.id
        )
    })?;
    let adopted = sig.adopted();
    ctx.check(adopted.contains(&facts.id), || {
        "the real container was not adopted after a restart".into()
    })?;
    for (what, id) in [("copied-label", &copied), ("name-only", &named)] {
        ctx.check(!adopted.contains(id), || {
            format!("a {what} lookalike {id} was adopted")
        })?;
        ctx.check(sig.untouched(id), || {
            format!("a {what} lookalike {id} was touched")
        })?;
    }
    ctx.check(view(ctx, &r.scope)?.lifecycle == Lifecycle::Running, || {
        "a restart with lookalikes present changed the running service".into()
    })?;

    // Ending the real service leaves the lookalikes alone.
    submit(
        ctx,
        &env(
            &r.session,
            &r.scope,
            None,
            Some(&r.inc),
            Mutation::Stop { grace_secs: 1 },
        ),
    )?;
    submit(
        ctx,
        &env(&r.session, &r.scope, None, Some(&r.inc), Mutation::Remove),
    )?;
    for id in [&copied, &named] {
        ctx.check(sig.untouched(id), || {
            format!("removing the service touched the lookalike {id}")
        })?;
    }
    Ok(())
}

// ---- events -------------------------------------------------------------------

fn events_replay(ctx: &Ctx) -> R {
    let f = ctx.faults()?;
    // Read from the head as it is now, so the backlog of earlier cases is not in the way.
    let base = ctx.backend.snapshot(&new_scope("head"))?.cursor;
    let r = start(ctx, "ev")?;
    let (first, gap) = drain(ctx.backend.events(&r.scope, base)?);
    ctx.check(gap.is_none(), || format!("an unexpected gap {gap:?}"))?;
    ctx.check(first.len() >= 3, || {
        format!("only {} events for a started service", first.len())
    })?;
    ctx.check(
        first.windows(2).all(|w| w[0].cursor.0 < w[1].cursor.0),
        || "event cursors do not increase".into(),
    )?;
    f.restart().map_err(CaseError::Fail)?;
    let (again, gap) = drain(ctx.backend.events(&r.scope, base)?);
    // A provider that adopts no job across a restart records the end of the running incarnation that
    // died with its server, once, after the events that were already there. Those still replay
    // unchanged, and the replay is the same after a second restart.
    if f.adoption().is_err() {
        ctx.check(gap.is_none(), || {
            format!("an unexpected gap {gap:?} after a restart")
        })?;
        ctx.check(
            again.len() > first.len() && again[..first.len()] == first[..],
            || {
                format!(
                    "a restart changed the replay of the {} events before it ({} after it)",
                    first.len(),
                    again.len()
                )
            },
        )?;
        let added = &again[first.len()..];
        let names: Vec<String> = added
            .iter()
            .map(|e| format!("{}@{}", e.kind, e.cursor.0))
            .collect();
        ctx.check(
            added.iter().all(|e| {
                e.kind == "lifecycle"
                    && e.cursor.0 > first.last().unwrap().cursor.0
                    && e.incarnation.as_ref() == Some(&r.inc)
            }),
            || format!("the restart added events {names:?} that are not the running incarnation's lifecycle, after the head"),
        )?;
        ended_with_its_server(ctx, f, &r, base, "the replayed service")?;
        let (settled, _) = drain(ctx.backend.events(&r.scope, base)?);
        f.restart().map_err(CaseError::Fail)?;
        let (later, gap) = drain(ctx.backend.events(&r.scope, base)?);
        ctx.check(gap.is_none() && later == settled, || {
            format!(
                "a second restart changed the replay ({} then {} events)",
                settled.len(),
                later.len()
            )
        })?;
        let last = later.last().unwrap().cursor;
        let (rest, gap) = drain(ctx.backend.events(&r.scope, last)?);
        ctx.check(rest.is_empty() && gap.is_none(), || {
            format!("resuming at the head returned {} events", rest.len())
        })?;
        let ahead = ctx.backend.events(&r.scope, Cursor(u64::MAX / 2));
        return ctx.check(matches!(ahead, Err(BackendError::Refused(_))), || {
            "a cursor ahead of the head was accepted".into()
        });
    }
    ctx.check(gap.is_none() && again == first, || {
        format!(
            "a restart changed the replay ({} then {} events)",
            first.len(),
            again.len()
        )
    })?;
    let last = first.last().unwrap().cursor;
    let (rest, gap) = drain(ctx.backend.events(&r.scope, last)?);
    ctx.check(rest.is_empty() && gap.is_none(), || {
        format!("resuming at the head returned {} events", rest.len())
    })?;
    let ahead = ctx.backend.events(&r.scope, Cursor(u64::MAX / 2));
    ctx.check(matches!(ahead, Err(BackendError::Refused(_))), || {
        "a cursor ahead of the head was accepted".into()
    })
}

fn image_admission(ctx: &Ctx) -> R {
    let s_id = session();
    let sc = new_scope("img-adm");

    // 1. Prepare with an unauthorized image repository fails or is refused.
    let mut unauth_spec = spec(ctx, "/bin/a");
    unauth_spec.image = ImageRef {
        repository: "unauthorized/malicious".into(),
        digest: format!("sha256:{}", "e".repeat(64)),
    };
    submit(
        ctx,
        &env(
            &s_id,
            &sc,
            None,
            None,
            Mutation::Create { spec: unauth_spec },
        ),
    )?;
    let prep = env(&s_id, &sc, Some(1), None, Mutation::Prepare);
    let prep_res = ctx.backend.submit(&prep);
    match prep_res {
        Err(BackendError::Refused(_)) => ctx.check(true, String::new)?,
        Ok(op) if matches!(op.state, OperationState::Failed { .. }) => {
            ctx.check(true, String::new)?
        }
        other => {
            return Err(CaseError::Fail(format!(
                "an unauthorized image was not refused: {other:?}"
            )))
        }
    }

    // 2. Prepare with the authorized workload image succeeds.
    let sc2 = new_scope("img-auth");
    let auth_spec = spec(ctx, "/bin/a");
    submit(
        ctx,
        &env(
            &s_id,
            &sc2,
            None,
            None,
            Mutation::Create { spec: auth_spec },
        ),
    )?;
    let prep_op = submit(ctx, &env(&s_id, &sc2, Some(1), None, Mutation::Prepare))?;
    ctx.check(prep_op.is_succeeded(), || {
        "authorized prepare failed".into()
    })?;

    // Clean up
    let inc = view(ctx, &sc2)?.incarnation;
    if let Some(inc) = inc {
        let _ = ctx
            .backend
            .submit(&env(&s_id, &sc2, None, Some(&inc), Mutation::Remove));
    }
    Ok(())
}

fn readiness_and_ingress(ctx: &Ctx) -> R {
    // Plan: fastenv-native-readiness-ingress-body. A provider that exposes a job only through the relay
    // runs the Native body (cases_readiness.rs); every other provider runs the Docker body below, unchanged.
    if ctx.caps.network_admission == NetworkAdmission::Relay {
        return readiness::through_the_relay(ctx);
    }
    ctx.require_exec()?;
    let mut s = spec(ctx, "/bin/sleep");
    s.network.ingress = vec!["127.0.0.1:19090:9090".into()];
    s.readiness = Some(ReadinessProbe::Exec {
        command: ctx.workload.exec.clone(),
    });

    let running = start_with(ctx, "ready", s)?;
    let snap = ctx.backend.snapshot(&running.scope)?;
    let svc = snap
        .services
        .iter()
        .find(|sv| sv.scope == running.scope)
        .ok_or_else(|| CaseError::Fail("service not found in snapshot".into()))?;
    ctx.check(svc.health == HealthState::Healthy, || {
        format!("expected Healthy health state, got {:?}", svc.health)
    })?;
    if let Ok(sig) = ctx.signals() {
        if let Ok(Some(facts)) = sig.facts(&running.inc) {
            ctx.check(facts.network_mode == "bridge", || {
                format!(
                    "expected bridge network mode for ingress, got {:?}",
                    facts.network_mode
                )
            })?;
        }
    }

    // Clean up
    let s_id = session();
    let _ = ctx.backend.submit(&env(
        &s_id,
        &running.scope,
        None,
        Some(&running.inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let _ = ctx.backend.submit(&env(
        &s_id,
        &running.scope,
        None,
        Some(&running.inc),
        Mutation::Remove,
    ));
    Ok(())
}

fn events_gap(ctx: &Ctx) -> R {
    let f = ctx.faults()?;
    f.limit_event_retention(4).map_err(CaseError::Fail)?;
    let body = (|| -> R {
        let r = start(ctx, "gap")?;
        let (events, gap) = drain(ctx.backend.events(&r.scope, Cursor(0))?);
        ctx.check(events.is_empty(), || {
            "a gap delivered events before it".into()
        })?;
        let (rev, earliest) =
            gap.ok_or_else(|| CaseError::Fail("an old cursor got no explicit gap".into()))?;
        ctx.check(earliest.0 > 1, || {
            format!("the gap names earliest cursor {}", earliest.0)
        })?;
        let snap = ctx.backend.snapshot(&r.scope)?;
        ctx.check(snap.revision >= rev, || {
            "the snapshot is older than the gap".into()
        })?;
        ctx.check(
            snap.services.iter().any(|v| {
                v.incarnation.as_ref() == Some(&r.inc) && v.lifecycle == Lifecycle::Running
            }),
            || "the snapshot does not name the running incarnation".into(),
        )?;
        let (none, gap) = drain(ctx.backend.events(&r.scope, snap.cursor)?);
        ctx.check(none.is_empty() && gap.is_none(), || {
            "resuming at the snapshot cursor is not clean".into()
        })?;
        // A lifecycle move writes an event on every provider, and needs no exec.
        let e = env(
            &r.session,
            &r.scope,
            Some(1),
            Some(&r.inc),
            Mutation::Stop { grace_secs: 1 },
        );
        submit(ctx, &e)?;
        let (after, gap) = drain(ctx.backend.events(&r.scope, snap.cursor)?);
        ctx.check(gap.is_none() && !after.is_empty(), || {
            "events after the snapshot cursor were not delivered".into()
        })
    })();
    // Leave the fixture as it was found, whatever happened.
    let restored = f.limit_event_retention(crate::journal::DEFAULT_MAX_EVENTS);
    body?;
    restored.map_err(CaseError::Fail)
}
