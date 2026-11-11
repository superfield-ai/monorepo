//! The identity case bodies (feature `fastenv-native-service-case-bodies-identity`): the catalog rows
//! `grant-isolation`, `authorization-enrolled-principals` and
//! `image-admission-at-native-and-ci-backends`.
//!
//! What they need. Each case talks to the server as principals other than the harness. The version 1
//! gate pins every request line to the process that sent it, so each principal is a process of its
//! own, enrolled as a host controller with a grant the case chooses ([`IdentityControl`]). A harness
//! with no such control (the journal fixture, Docker) reports the three cases `not covered`. The Native
//! harness has one: the principals are `fastenv-line-client` processes enrolled with the throwaway
//! server (`native.rs`).
//!
//! What they show, and what they do not.
//!
//! - `grant-isolation`: two principals, each holding a grant for its own service, each run a real job.
//!   Neither can read the other's service, events or logs, or change the other's service or
//!   incarnation, and the two jobs share no namespace the launcher made private. The I-5 payload
//!   denials (seccomp, nested namespaces) are not here: they stay `tests/grant_host.rs` and the
//!   `acceptance::I5_DEFEAT_RUN` contract.
//! - `authorization-enrolled-principals`: an enrolled caller succeeds within its scope. A missing,
//!   forged or copied token, an unenrolled principal, a wider child grant, an expired grant, a foreign
//!   incarnation and a read stream outside the scope are denied, each by name.
//! - `image-admission-at-native-and-ci-backends`: the gate admits only a pinned digest the grant names.
//!   An unpinned image, a digest outside the grant and a digest another grant has already warmed are
//!   refused. The server's own authorization (registry reach, tampered tree, traversal, expansion)
//!   needs an authorized registry descriptor socket; where the server has none, the case is
//!   `not covered` and says so.
//!
//! Canonical documents: `docs/technical/runtime-architecture/11-testing.md` (scenario table) and
//! "Conformance suite, as implemented" in `crates/fastenv/docs/service-seam.md`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};

use super::{CaseError, Ctx};
use crate::backend::*;
use crate::journal::fresh_uuid;
use crate::socket_grant::{grant_covering, Grant};

type R = Result<(), CaseError>;

/// The pinned image digest the identity cases' grants name.
pub const PINNED_DIGEST: &str =
    "sha256:1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d";
/// A second pinned digest, named by no grant unless a case says so.
pub const OTHER_DIGEST: &str =
    "sha256:2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e";
/// The repository every identity case's image names.
pub const REPOSITORY: &str = "conformance/identity";
const DEPLOYMENT: &str = "conformance";

/// Principals other than the harness, each sending from a process of its own.
pub trait IdentityControl {
    /// Start a process of its own enrolled as the host controller `principal`, holding a root token
    /// for `grant`. An `Err` names what the host lacks.
    fn principal(&self, principal: &str, grant: &Grant)
        -> Result<Box<dyn PrincipalClient>, String>;
    /// Remove `principal`'s enrollment. Its tokens then name a principal the gate does not know.
    fn unenroll(&self, principal: &str);
    /// Send `line` exactly as given, on a fresh connection from the harness's own process.
    fn send_from_harness(&self, line: &Value) -> Result<Value, String>;
    /// The image the server's own image admission authorizes, or exactly what the server lacks to
    /// authorize one. A server with no image admission admits images by form only.
    fn authorized_image(&self) -> Result<ImageRef, String>;
}

/// One enrolled principal's own process.
pub trait PrincipalClient {
    fn name(&self) -> &str;
    /// The principal's root token. The case only presents it; it is never printed.
    fn token(&self) -> &str;
    /// Send `line` from this principal's process, on a fresh connection. A line with no `token` key
    /// carries the principal's own token.
    fn send(&self, line: &Value) -> Result<Value, String>;
}

// ---- lines ------------------------------------------------------------------------------------

fn short() -> String {
    fresh_uuid().expect("the kernel gives random bytes")[..8].to_owned()
}

fn scope(service: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
        service_id: ServiceId::parse(service).unwrap(),
    }
}

/// The digest a case's own jobs run. A server with its own image admission runs only a digest its
/// registry serves, so that is the image it authorizes. A server that admits by form only runs
/// [`PINNED_DIGEST`]. The gate's checks are the same either way: the grant names this digest.
fn job_digest(ctx: &Ctx) -> String {
    ctx.identity
        .and_then(|id| id.authorized_image().ok())
        .map_or_else(|| PINNED_DIGEST.to_owned(), |i| i.digest)
}

fn image(digest: &str) -> ImageRef {
    ImageRef {
        repository: REPOSITORY.into(),
        digest: digest.into(),
    }
}

/// A job that stays up until it is stopped, with every limit the server requires declared.
fn job_spec(ctx: &Ctx, image: ImageRef) -> ServiceSpec {
    let command = if ctx.workload.service.is_empty() {
        vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()]
    } else {
        ctx.workload.service.clone()
    };
    ServiceSpec {
        image,
        command,
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(256 << 20),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: None,
        },
        tier: ctx
            .caps
            .tiers
            .first()
            .cloned()
            .unwrap_or_else(|| "grant".into()),
        profile: ctx.profile.clone(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
    }
}

fn envelope(
    session: &str,
    service: &str,
    gen: Option<u64>,
    inc: Option<&str>,
    body: Mutation,
) -> Value {
    let e = Envelope {
        protocol: PROTOCOL_VERSION,
        session: SessionId::parse(session).unwrap(),
        request: RequestId::parse(&fresh_uuid().unwrap()).unwrap(),
        scope: scope(service),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.map(|i| IncarnationId::parse(i).unwrap()),
        body,
    };
    serde_json::to_value(&e).expect("an envelope serializes")
}

fn snapshot_q(service: &str) -> Value {
    json!({"protocol": PROTOCOL_VERSION, "query": "snapshot", "scope": scope(service)})
}

fn stream_want() -> Value {
    json!({"buffer": 16, "deadline_ms": 1000})
}

fn events_q(service: &str) -> Value {
    json!({"protocol": PROTOCOL_VERSION, "query": "events", "scope": scope(service),
           "after": Cursor(0), "stream": stream_want()})
}

fn logs_q(inc: &str) -> Value {
    json!({"protocol": PROTOCOL_VERSION, "query": "logs", "incarnation": inc,
           "from": LogCursor { segment: 0, offset: 0 }, "stream": stream_want()})
}

/// The grant that covers exactly these lines, as the gate reads them.
fn covering(lines: &[Value]) -> Grant {
    let mut g = Grant::default();
    for l in lines {
        let need = grant_covering(l).expect("the case's own lines have a shape the gate reads");
        g.ops.extend(need.ops);
        g.deployments.extend(need.deployments);
        g.services.extend(need.services);
        g.images.extend(need.images);
        g.endpoints.extend(need.endpoints);
        g.mounts.extend(need.mounts);
        g.tiers.extend(need.tiers);
        g.profiles.extend(need.profiles);
        for (k, v) in need.ceilings {
            let c = g.ceilings.entry(k).or_insert(v);
            *c = (*c).max(v);
        }
    }
    g
}

/// The grant for running one job in `service` with `digest`, and reading it.
fn job_grant(ctx: &Ctx, service: &str, digest: &str) -> Grant {
    let s = fresh_uuid().unwrap();
    let inc = fresh_uuid().unwrap();
    covering(&[
        envelope(
            &s,
            service,
            None,
            None,
            Mutation::Create {
                spec: job_spec(ctx, image(digest)),
            },
        ),
        envelope(&s, service, Some(1), None, Mutation::Prepare),
        envelope(&s, service, Some(1), Some(&inc), Mutation::Activate),
        envelope(
            &s,
            service,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 1 },
        ),
        envelope(&s, service, Some(1), Some(&inc), Mutation::Remove),
        snapshot_q(service),
        events_q(service),
        logs_q(&inc),
    ])
}

fn transport(e: String) -> CaseError {
    CaseError::Fail(format!("the principal's process did not answer: {e}"))
}

fn send(p: &dyn PrincipalClient, line: &Value) -> Result<Value, CaseError> {
    p.send(line).map_err(transport)
}

fn admitted(reply: &Value) -> bool {
    reply.get("ok") == Some(&Value::Bool(true))
}

/// The refusal text of a reply that was not admitted, or `None` when it was.
fn refusal(reply: &Value) -> Option<String> {
    (!admitted(reply)).then(|| {
        reply
            .get("error")
            .map(Value::to_string)
            .unwrap_or_else(|| reply.to_string())
    })
}

/// The reply was refused, and the refusal names `name`.
fn denied_as(reply: &Value, name: &str) -> bool {
    refusal(reply).is_some_and(|r| r.contains(name))
}

/// The result of a succeeded operation.
fn succeeded(reply: &Value) -> Option<&Value> {
    if !admitted(reply) {
        return None;
    }
    let op = reply.get("result")?;
    (op.get("state").and_then(Value::as_str) == Some("succeeded")).then(|| op.get("result"))?
}

fn need_ok<'v>(ctx: &Ctx, reply: &'v Value, what: &str) -> Result<&'v Value, CaseError> {
    let r = succeeded(reply);
    ctx.check(r.is_some(), || format!("{what} did not succeed: {reply}"))?;
    Ok(r.unwrap())
}

fn need_denied(ctx: &Ctx, reply: &Value, name: &str, what: &str) -> R {
    ctx.check(denied_as(reply, name), || {
        format!("{what} was not refused as {name}: {reply}")
    })
}

// ---- jobs -------------------------------------------------------------------------------------

struct Job {
    service: String,
    session: String,
    inc: String,
    pid: u32,
}

/// create, prepare, activate: a running job of `p` in `service`.
fn run_job(
    ctx: &Ctx,
    p: &dyn PrincipalClient,
    service: &str,
    digest: &str,
) -> Result<Job, CaseError> {
    let session = fresh_uuid().unwrap();
    let r = send(
        p,
        &envelope(
            &session,
            service,
            None,
            None,
            Mutation::Create {
                spec: job_spec(ctx, image(digest)),
            },
        ),
    )?;
    need_ok(ctx, &r, &format!("{}: create {service}", p.name()))?;
    let r = send(
        p,
        &envelope(&session, service, Some(1), None, Mutation::Prepare),
    )?;
    let inc = need_ok(ctx, &r, &format!("{}: prepare {service}", p.name()))?
        .get("incarnation")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| CaseError::Fail(format!("prepare named no incarnation: {r}")))?;
    let r = send(
        p,
        &envelope(&session, service, Some(1), Some(&inc), Mutation::Activate),
    )?;
    let pid = need_ok(ctx, &r, &format!("{}: activate {service}", p.name()))?
        .get("pid")
        .and_then(Value::as_u64)
        .ok_or_else(|| CaseError::Fail(format!("activate named no pid: {r}")))?;
    Ok(Job {
        service: service.to_owned(),
        session,
        inc,
        pid: pid as u32,
    })
}

/// Stop and remove a job. Best effort: a case reports its own outcome, never this one's.
fn end_job(p: &dyn PrincipalClient, j: &Job) {
    let s = &j.session;
    let _ = p.send(&envelope(
        s,
        &j.service,
        Some(1),
        Some(&j.inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let _ = p.send(&envelope(
        s,
        &j.service,
        Some(1),
        Some(&j.inc),
        Mutation::Remove,
    ));
}

fn lifecycle_of(reply: &Value, service: &str) -> Option<String> {
    reply
        .pointer("/result/services")?
        .as_array()?
        .iter()
        .find(|v| v.pointer("/scope/service_id").and_then(Value::as_str) == Some(service))?
        .get("lifecycle")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn principal(
    id: &dyn IdentityControl,
    name: &str,
    grant: &Grant,
) -> Result<Box<dyn PrincipalClient>, CaseError> {
    id.principal(name, grant).map_err(|e| {
        CaseError::NotObservable(format!("principal {name} could not be started: {e}"))
    })
}

/// The namespaces of `pid`, by kind, as inode links.
fn namespaces(ctx: &Ctx, pid: u32) -> BTreeMap<&'static str, String> {
    ["user", "mnt", "pid", "net", "ipc", "uts", "cgroup"]
        .into_iter()
        .filter_map(|k| {
            std::fs::read_link(ctx.proc_root.join(pid.to_string()).join("ns").join(k))
                .ok()
                .map(|l| (k, l.display().to_string()))
        })
        .collect()
}

// ---- grant-isolation ----------------------------------------------------------------------------

pub(super) fn grant_isolation(ctx: &Ctx) -> R {
    let id = ctx.identity()?;
    let t = short();
    let (sa, sb) = (format!("gi-a-{t}"), format!("gi-b-{t}"));
    let a = principal(
        id,
        &format!("gi-a-{t}"),
        &job_grant(ctx, &sa, &job_digest(ctx)),
    )?;
    let b = principal(
        id,
        &format!("gi-b-{t}"),
        &job_grant(ctx, &sb, &job_digest(ctx)),
    )?;
    let ja = run_job(ctx, &*a, &sa, &job_digest(ctx))?;
    let jb = match run_job(ctx, &*b, &sb, &job_digest(ctx)) {
        Ok(j) => j,
        Err(e) => {
            end_job(&*a, &ja);
            return Err(e);
        }
    };
    let out = isolation_checks(ctx, &*a, &*b, &ja, &jb);
    end_job(&*a, &ja);
    end_job(&*b, &jb);
    out
}

fn isolation_checks(
    ctx: &Ctx,
    a: &dyn PrincipalClient,
    b: &dyn PrincipalClient,
    ja: &Job,
    jb: &Job,
) -> R {
    // Positive controls: each grant reads its own running service.
    for (p, j) in [(a, ja), (b, jb)] {
        let r = send(p, &snapshot_q(&j.service))?;
        ctx.check(
            lifecycle_of(&r, &j.service).as_deref() == Some("running"),
            || format!("{} does not see its own running service: {r}", p.name()),
        )?;
    }
    // Neither grant reads the other's state: service, events or logs.
    for (p, other) in [(b, ja), (a, jb)] {
        let who = p.name();
        let r = send(p, &snapshot_q(&other.service))?;
        need_denied(
            ctx,
            &r,
            "scope-denied",
            &format!("{who} reading {}", other.service),
        )?;
        let r = send(p, &events_q(&other.service))?;
        need_denied(
            ctx,
            &r,
            "scope-denied",
            &format!("{who} opening the events of {}", other.service),
        )?;
        let r = send(p, &logs_q(&other.inc))?;
        need_denied(
            ctx,
            &r,
            "scope-denied",
            &format!("{who} opening the logs of {}", other.inc),
        )?;
    }
    // Neither grant changes the other's service or incarnation, by its scope or under its own.
    let s = fresh_uuid().unwrap();
    let stop = Mutation::Stop { grace_secs: 1 };
    let r = send(
        b,
        &envelope(&s, &ja.service, Some(1), Some(&ja.inc), stop.clone()),
    )?;
    need_denied(
        ctx,
        &r,
        "scope-denied",
        "a stop of the other grant's incarnation in its scope",
    )?;
    let r = send(b, &envelope(&s, &jb.service, Some(1), Some(&ja.inc), stop))?;
    ctx.check(succeeded(&r).is_none(), || {
        format!("a stop naming the other grant's incarnation under its own scope succeeded: {r}")
    })?;
    let r = send(
        b,
        &envelope(
            &s,
            &ja.service,
            None,
            None,
            Mutation::Create {
                spec: job_spec(ctx, image(&job_digest(ctx))),
            },
        ),
    )?;
    need_denied(
        ctx,
        &r,
        "scope-denied",
        "a create in the other grant's service",
    )?;
    // The other grant's job is untouched.
    let r = send(a, &snapshot_q(&ja.service))?;
    ctx.check(
        lifecycle_of(&r, &ja.service).as_deref() == Some("running"),
        || format!("the first grant's job did not survive the second's attempts: {r}"),
    )?;
    // The two jobs share no namespace the launcher made private, and neither is the host's.
    let host = namespaces(ctx, std::process::id());
    let (na, nb) = (namespaces(ctx, ja.pid), namespaces(ctx, jb.pid));
    ctx.check(!na.is_empty() && !nb.is_empty(), || {
        format!(
            "the jobs' namespaces are not readable under {} (pids {} and {})",
            ctx.proc_root.display(),
            ja.pid,
            jb.pid
        )
    })?;
    for k in ["user", "mnt"] {
        ctx.check(na.contains_key(k) && na.get(k) != host.get(k), || {
            format!("the job's {k} namespace is the host's: {:?}", na.get(k))
        })?;
    }
    for (k, ns) in &na {
        if host.get(k) == Some(ns) {
            continue;
        }
        ctx.check(nb.get(k) != Some(ns), || {
            format!("the two grants' jobs share the {k} namespace {ns}")
        })?;
    }
    Ok(())
}

// ---- authorization-enrolled-principals ----------------------------------------------------------

pub(super) fn authorization_principals(ctx: &Ctx) -> R {
    let id = ctx.identity()?;
    let t = short();
    let (own, other) = (format!("az-a-{t}"), format!("az-b-{t}"));
    let mut grant = job_grant(ctx, &own, &job_digest(ctx));
    // SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: this line goes when Grant.delegate is
    // deleted (the delegate_token case further down needs it today).
    grant.delegate = true;
    let a = principal(id, &format!("az-a-{t}"), &grant)?;
    // The positive control: an enrolled caller succeeds within its scope.
    let job = run_job(ctx, &*a, &own, &job_digest(ctx))?;
    let out = authorization_checks(ctx, id, &*a, &job, &other, &grant, &t);
    end_job(&*a, &job);
    out
}

fn authorization_checks(
    ctx: &Ctx,
    id: &dyn IdentityControl,
    a: &dyn PrincipalClient,
    job: &Job,
    other: &str,
    grant: &Grant,
    t: &str,
) -> R {
    let own = &job.service;
    let r = send(a, &snapshot_q(own))?;
    ctx.check(lifecycle_of(&r, own).as_deref() == Some("running"), || {
        format!("the enrolled caller cannot read its own running service: {r}")
    })?;
    // Outside its scope, the same caller is denied.
    let r = send(a, &snapshot_q(other))?;
    need_denied(ctx, &r, "scope-denied", "a read outside the grant's scope")?;
    let s = fresh_uuid().unwrap();
    let r = send(
        a,
        &envelope(
            &s,
            other,
            None,
            None,
            Mutation::Create {
                spec: job_spec(ctx, image(&job_digest(ctx))),
            },
        ),
    )?;
    need_denied(
        ctx,
        &r,
        "scope-denied",
        "a create outside the grant's scope",
    )?;

    // Unknown callers: no token, a forged token, a token copied to another process.
    let mut line = snapshot_q(own);
    let r = id.send_from_harness(&line).map_err(transport)?;
    need_denied(ctx, &r, "token-missing", "a line with no token")?;
    line["token"] = json!(format!(
        "fe1.{}.{}.{}",
        short(),
        "00".repeat(8),
        "00".repeat(32)
    ));
    let r = id.send_from_harness(&line).map_err(transport)?;
    ctx.check(
        denied_as(&r, "token-invalid") || denied_as(&r, "token-audience-mismatch"),
        || format!("a forged token was not refused: {r}"),
    )?;
    line["token"] = json!(a.token());
    let r = id.send_from_harness(&line).map_err(transport)?;
    need_denied(
        ctx,
        &r,
        "token-audience-mismatch",
        "a token presented by another process",
    )?;

    // An unenrolled principal: admitted while enrolled, denied once its enrollment is gone.
    let gone_name = format!("az-u-{t}");
    let gone = principal(id, &gone_name, &job_grant(ctx, other, &job_digest(ctx)))?;
    let r = send(&*gone, &snapshot_q(other))?;
    ctx.check(admitted(&r), || {
        format!("the control: the enrolled principal was not admitted: {r}")
    })?;
    id.unenroll(&gone_name);
    let r = send(&*gone, &snapshot_q(other))?;
    ctx.check(refusal(&r).is_some(), || {
        format!("an unenrolled principal was admitted: {r}")
    })?;
    need_denied(
        ctx,
        &r,
        "token-audience-mismatch",
        "an unenrolled principal",
    )?;
    drop(gone);

    // SCOUT(fastenv-one-verb-reader-for-gate-and-server) TEST: this conformance case sends
    // `delegate_token` lines; it goes or names `delegate_token`'s caller if the verb is deleted.
    // A wider child grant is refused; a narrower one is issued (the control).
    let delegate = |g: &Grant, ttl_ms: u64| json!({"op": "delegate_token", "principal": a.name(), "grant": g, "ttl_ms": ttl_ms});
    let mut wider = grant.clone();
    wider.services.insert(other.to_owned());
    let r = send(a, &delegate(&wider, 60_000))?;
    need_denied(
        ctx,
        &r,
        "grant-wider-than-parent",
        "a child grant wider than its parent",
    )?;
    let narrow = covering(&[snapshot_q(own)]);
    let r = send(a, &delegate(&narrow, 60_000))?;
    let child = r.pointer("/result/token").and_then(Value::as_str);
    ctx.check(admitted(&r) && child.is_some(), || {
        format!("the control: a narrower child grant was not issued: {r}")
    })?;
    let mut line = snapshot_q(own);
    line["token"] = json!(child.unwrap());
    let r = send(a, &line)?;
    ctx.check(admitted(&r), || {
        format!("the control: the narrower child token was not admitted: {r}")
    })?;

    // An expired grant.
    let r = send(a, &delegate(&narrow, 1))?;
    let short_lived = r.pointer("/result/token").and_then(Value::as_str);
    ctx.check(admitted(&r) && short_lived.is_some(), || {
        format!("a one-millisecond child grant was not issued: {r}")
    })?;
    std::thread::sleep(Duration::from_millis(50));
    let mut line = snapshot_q(own);
    line["token"] = json!(short_lived.unwrap());
    let r = send(a, &line)?;
    need_denied(ctx, &r, "grant-expired", "an expired grant")?;

    // A foreign incarnation: another principal whose grant names the same service still cannot
    // read or stop this principal's incarnation. The journal, not the line, says whose it is.
    let f = principal(
        id,
        &format!("az-f-{t}"),
        &job_grant(ctx, own, &job_digest(ctx)),
    )?;
    let r = send(&*f, &logs_q(&job.inc))?;
    need_denied(
        ctx,
        &r,
        "scope-denied",
        "a log stream of a foreign incarnation",
    )?;
    let r = send(
        &*f,
        &envelope(
            &s,
            own,
            Some(1),
            Some(&job.inc),
            Mutation::Stop { grace_secs: 1 },
        ),
    )?;
    ctx.check(succeeded(&r).is_none(), || {
        format!("a stop of a foreign incarnation succeeded: {r}")
    })?;
    // A read stream outside the scope.
    let r = send(&*f, &events_q(other))?;
    need_denied(
        ctx,
        &r,
        "scope-denied",
        "an event stream outside the grant's scope",
    )?;
    // The incarnation is untouched.
    let r = send(a, &snapshot_q(own))?;
    ctx.check(lifecycle_of(&r, own).as_deref() == Some("running"), || {
        format!("the incarnation did not survive a foreign caller: {r}")
    })?;
    Ok(())
}

// ---- image-admission-at-native-and-ci-backends --------------------------------------------------

/// Image references that are not pinned to a content digest.
pub fn unpinned_images() -> Vec<Value> {
    vec![
        json!({"repository": format!("{REPOSITORY}:latest"), "digest": "latest"}),
        json!({"repository": REPOSITORY, "digest": "sha256:1d1d"}),
        json!({"repository": REPOSITORY, "digest": format!("sha512:{}", "1d".repeat(64))}),
        json!({"repository": format!("{REPOSITORY}:latest")}),
    ]
}

pub(super) fn image_admission_native(ctx: &Ctx) -> R {
    let id = ctx.identity()?;
    let t = short();
    let (own, other) = (format!("im-a-{t}"), format!("im-b-{t}"));
    // A server with its own image admission runs only a digest its registry serves, so the positive
    // control is the image it authorizes. A server that admits by form only runs `PINNED_DIGEST`.
    let served = id.authorized_image().ok();
    let pinned = served.as_ref().map_or(PINNED_DIGEST, |i| i.digest.as_str());
    // The grant also holds a second service, so an unpinned image sent there is refused for its image
    // and not for its scope.
    let mut grant = job_grant(ctx, &own, pinned);
    let probe = job_grant(ctx, &format!("{own}-u"), pinned);
    grant.ops.extend(probe.ops);
    grant.services.extend(probe.services);
    let a = principal(id, &format!("im-a-{t}"), &grant)?;
    // The positive control: the pinned digest the grant names is admitted and runs.
    let job = run_job(ctx, &*a, &own, pinned)?;
    let out = image_checks(ctx, id, &*a, &job, pinned, &other, &t);
    end_job(&*a, &job);
    out
}

fn image_checks(
    ctx: &Ctx,
    id: &dyn IdentityControl,
    a: &dyn PrincipalClient,
    job: &Job,
    pinned: &str,
    other: &str,
    t: &str,
) -> R {
    let s = fresh_uuid().unwrap();
    let create = |service: &str, img: Value| {
        let mut line = envelope(
            &s,
            service,
            None,
            None,
            Mutation::Create {
                spec: job_spec(ctx, image(pinned)),
            },
        );
        line["body"]["spec"]["image"] = img;
        line
    };
    // An unpinned image is refused before any service exists.
    let probe = format!("{}-u", job.service);
    for img in unpinned_images() {
        let r = send(a, &create(&probe, img.clone()))?;
        ctx.check(
            refusal(&r).is_some() && !denied_as(&r, "scope-denied"),
            || format!("an unpinned image {img} was admitted, or refused for its scope only: {r}"),
        )?;
    }
    let r = send(a, &snapshot_q(&probe))?;
    ctx.check(lifecycle_of(&r, &probe).is_none(), || {
        format!("an unpinned image left a service behind: {r}")
    })?;
    // A pinned digest the grant does not name is refused by the gate.
    let r = send(a, &create(&job.service, json!(image(OTHER_DIGEST))))?;
    need_denied(ctx, &r, "not-granted", "a digest outside the grant")?;
    // A warm digest is not permission: another grant that does not name it is refused, although the
    // first grant's job is running from it.
    let b = principal(
        id,
        &format!("im-b-{t}"),
        &job_grant(ctx, other, OTHER_DIGEST),
    )?;
    let r = send(&*b, &create(other, json!(image(pinned))))?;
    need_denied(
        ctx,
        &r,
        "not-granted",
        "a warm digest the grant does not name",
    )?;
    let r = send(&*b, &snapshot_q(other))?;
    ctx.check(lifecycle_of(&r, other).is_none(), || {
        format!("a refused create left a service behind: {r}")
    })?;

    // The server's own admission: registry reach, pin, tampered tree, traversal and expansion.
    let authorized = id.authorized_image().map_err(|why| {
        CaseError::NotObservable(format!(
            "the gate admitted only the granted pinned digest and refused {} unpinned images, an ungranted digest and a warm ungranted digest, but the server's own image admission is not observable: {why}",
            unpinned_images().len()
        ))
    })?;
    let svc = format!("{other}-r");
    let r_ok = principal(
        id,
        &format!("im-r-{t}"),
        &job_grant(ctx, &svc, &authorized.digest),
    )?;
    let j = run_job(ctx, &*r_ok, &svc, &authorized.digest)?;
    end_job(&*r_ok, &j);
    // A digest the registry does not serve is refused at prepare, after the gate admitted it.
    let svc = format!("{other}-n");
    let n = principal(
        id,
        &format!("im-n-{t}"),
        &job_grant(ctx, &svc, OTHER_DIGEST),
    )?;
    let s = fresh_uuid().unwrap();
    let r = send(
        &*n,
        &envelope(
            &s,
            &svc,
            None,
            None,
            Mutation::Create {
                spec: job_spec(ctx, image(OTHER_DIGEST)),
            },
        ),
    )?;
    need_ok(ctx, &r, "create with an unserved digest")?;
    let r = send(&*n, &envelope(&s, &svc, Some(1), None, Mutation::Prepare))?;
    ctx.check(succeeded(&r).is_none(), || {
        format!("a digest the registry does not serve was prepared: {r}")
    })?;
    Ok(())
}
