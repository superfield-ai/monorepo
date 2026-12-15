//! The Native body of the catalog row `readiness-health-and-ingress` (feature
//! `fastenv-native-readiness-ingress-body`).
//!
//! A provider that admits exposure through the relay (`NetworkAdmission::Relay`)
//! never publishes a raw port and never runs an exec probe: an ingress is a
//! declared endpoint name, and a readiness probe reaches the job only through a
//! declared health endpoint (`backend.rs` `admit_exposure`). The Docker body in
//! `cases.rs` asks for the raw `127.0.0.1:19090:9090` and an exec probe, so it
//! cannot pass here. This body asks for the relay's shape instead.
//!
//! Denials first. Each must be refused by field before any side effect, with no
//! service left behind: an undeclared ingress name, the Docker-shaped raw
//! ingress, an exec readiness probe, a probe on a port no health endpoint
//! declares, and an `http` probe of a path the endpoint does not scope.
//!
//! Then the positive path, when the harness serves [`IngressControl`]: the
//! harness declared one ingress and one health endpoint on the same job port
//! and names the program the job runs to serve it.
//!
//! - An `http` job: the spec names the declared ingress and an `http` probe of
//!   a scoped path. `activate` must report the job ready from a GET of that
//!   path (status 2xx, the path it asked for). The case then connects to the
//!   declared ingress on host loopback itself and must read the job's fresh
//!   token back.
//! - A `tcp` job: the spec names no ingress and a `tcp` probe of the same port.
//!   `activate` must report it ready from a plain connect (no path, no HTTP
//!   status). The ingress the spec did not name is not opened for it: nothing
//!   on the declared ingress address returns its token.
//!
//! A job that never becomes ready fails the case: `activate` reports it not
//! ready, and a readiness that was not measured is never read as ready. With
//! no [`IngressControl`] the case says what is missing and is never passed.
//!
//! [`IngressControl`]: super::super::IngressControl
//!
//! Canonical documents: the Lifecycle row of
//! `docs/technical/runtime-architecture/11-testing.md`, and "Conformance suite"
//! in `crates/fastenv/docs/service-seam.md`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use super::super::IngressControl;
use super::*;

/// True when the provider holds no service for `scope`: a refused create left nothing behind.
fn absent(ctx: &Ctx, scope: &Scope) -> bool {
    match ctx.backend.snapshot(scope) {
        Ok(s) => !s.services.iter().any(|v| &v.scope == scope),
        Err(_) => true,
    }
}

pub(super) fn through_the_relay(ctx: &Ctx) -> R {
    let s = session();
    let undeclared = format!("undeclared-{}", &uuid()[..8]);
    let mut denials: Vec<(&str, ServiceSpec, &str)> = Vec::new();

    let mut d = spec(ctx, "/bin/ready");
    d.network.ingress = vec![undeclared];
    denials.push(("an undeclared ingress endpoint", d, "network.ingress"));
    let mut d = spec(ctx, "/bin/ready");
    d.network.ingress = vec!["127.0.0.1:19090:9090".into()];
    denials.push(("a raw published port", d, "network.ingress"));
    let mut d = spec(ctx, "/bin/ready");
    d.readiness = Some(ReadinessProbe::Exec {
        command: ctx.workload.exec.clone(),
    });
    denials.push(("an exec readiness probe", d, "readiness"));
    let mut free = 18_080u16;
    while ctx.caps.health_endpoints.iter().any(|h| h.port == free) {
        free += 1;
    }
    let mut d = spec(ctx, "/bin/ready");
    d.readiness = Some(ReadinessProbe::Tcp {
        port: free,
        deadline_secs: None,
    });
    denials.push((
        "a readiness probe on no declared health endpoint",
        d,
        "readiness",
    ));
    if let Some(h) = ctx.caps.health_endpoints.first() {
        let mut d = spec(ctx, "/bin/ready");
        d.readiness = Some(ReadinessProbe::Http {
            port: h.port,
            path: format!("/not-scoped-{}", &uuid()[..8]),
            deadline_secs: None,
        });
        denials.push(("an http probe of an unscoped path", d, "readiness"));
    }
    let held: Vec<&str> = denials.iter().map(|(what, _, _)| *what).collect();
    for (what, sp, field) in denials {
        let scope = new_scope("ready-deny");
        let r = ctx
            .backend
            .submit(&env(&s, &scope, None, None, Mutation::Create { spec: sp }));
        ctx.check(
            matches!(&r, Err(BackendError::Refused(x)) if x.field.starts_with(field)),
            || format!("{what} was not refused on {field}: {r:?}"),
        )?;
        ctx.check(absent(ctx, &scope), || {
            format!("{what} was refused but left a service behind")
        })?;
    }

    let Some(ic) = ctx.ingress else {
        return Err(CaseError::NotObservable(format!(
            "the harness declares no ingress and health endpoint for a job server, so no job can be exposed or \
             probed: the server declares ingress {:?} and health {:?}, and the job's scratch root holds no program \
             that serves a port. These denials ran against the server and held: {}",
            ctx.caps.ingress_endpoints,
            ctx.caps
                .health_endpoints
                .iter()
                .map(|h| h.name.as_str())
                .collect::<Vec<_>>(),
            held.join(", ")
        )));
    };
    let name = ic.ingress_endpoint();
    let port = ic.job_port();
    ctx.check(ctx.caps.ingress_endpoints.contains(&name), || {
        format!(
            "the harness's ingress {name} is not among the declared ingress endpoints {:?}",
            ctx.caps.ingress_endpoints
        )
    })?;
    let health = ctx
        .caps
        .health_endpoints
        .iter()
        .find(|h| h.port == port)
        .cloned()
        .ok_or_else(|| {
            CaseError::Fail(format!(
                "no declared health endpoint probes the harness's job port {port}: {:?}",
                ctx.caps.health_endpoints
            ))
        })?;
    let path = health.paths.first().cloned().ok_or_else(|| {
        CaseError::Fail(format!(
            "the health endpoint {} scopes no path, so no http probe can be asked of it",
            health.name
        ))
    })?;

    // The http job: exposed through the declared ingress, probed by a GET of a scoped path.
    let token = format!("ready-{}", &uuid()[..12]);
    let mut sp = spec(ctx, "/bin/ready-http");
    sp.command = ic.server_argv(&token);
    sp.network.ingress = vec![name.clone()];
    sp.readiness = Some(ReadinessProbe::Http {
        port,
        path: path.clone(),
        deadline_secs: None,
    });
    let (run, activated) = activate(ctx, "ready-http", sp)?;
    let judged = (|| -> R {
        ready(ctx, &activated, &health.name, &path)?;
        ctx.check(
            activated
                .pointer("/readiness/status")
                .and_then(Value::as_u64)
                .is_some_and(|c| (200..300).contains(&c)),
            || format!("the http probe of {path} reported no 2xx status: {activated}"),
        )?;
        let got = fetch(ic, Duration::from_secs(10));
        ctx.check(
            matches!(&got, Ok(body) if body.starts_with("HTTP/1.0 200") && body.ends_with(&token)),
            || {
                format!(
                    "the declared ingress {name} at {} did not reach the job: {got:?}",
                    ic.host_addr()
                )
            },
        )
    })();
    end(ctx, &run);
    judged?;

    // The tcp job: the same port, probed by a plain connect, and no ingress named.
    let token = format!("ready-{}", &uuid()[..12]);
    let mut sp = spec(ctx, "/bin/ready-tcp");
    sp.command = ic.server_argv(&token);
    sp.readiness = Some(ReadinessProbe::Tcp {
        port,
        deadline_secs: None,
    });
    let (run, activated) = activate(ctx, "ready-tcp", sp)?;
    let judged = (|| -> R {
        ready(ctx, &activated, &health.name, "")?;
        ctx.check(
            activated
                .pointer("/readiness/status")
                .and_then(Value::as_u64)
                == Some(0)
                && activated
                    .pointer("/readiness/status_line")
                    .and_then(Value::as_str)
                    .is_some_and(|l| l.starts_with("tcp:")),
            || format!("the tcp probe was not a plain connect: {activated}"),
        )?;
        let got = fetch(ic, Duration::from_secs(2));
        ctx.check(!matches!(&got, Ok(body) if body.contains(&token)), || {
            format!("the ingress {name} was opened for a job whose spec did not name it: {got:?}")
        })
    })();
    end(ctx, &run);
    judged
}

/// create, prepare, activate. Returns the running job and `activate`'s own result.
fn activate(ctx: &Ctx, prefix: &str, sp: ServiceSpec) -> Result<(Running, Value), CaseError> {
    let s = session();
    let scope = new_scope(prefix);
    submit(
        ctx,
        &env(&s, &scope, None, None, Mutation::Create { spec: sp }),
    )?;
    submit(ctx, &env(&s, &scope, Some(1), None, Mutation::Prepare))?;
    let inc = view(ctx, &scope)?
        .incarnation
        .ok_or_else(|| CaseError::Fail("prepare produced no incarnation".into()))?;
    let run = Running {
        session: s,
        scope,
        inc,
    };
    let op = match submit(
        ctx,
        &env(
            &run.session,
            &run.scope,
            Some(1),
            Some(&run.inc),
            Mutation::Activate,
        ),
    ) {
        Ok(op) => op,
        Err(e) => {
            end(ctx, &run);
            return Err(e);
        }
    };
    let result = match op.state {
        OperationState::Succeeded { result } => result,
        other => {
            end(ctx, &run);
            return Err(CaseError::Fail(format!(
                "activate did not succeed: {other:?}"
            )));
        }
    };
    let v = view(ctx, &run.scope)?;
    if v.lifecycle != Lifecycle::Running {
        end(ctx, &run);
        return Err(CaseError::Fail(format!(
            "after activate the service is {:?}",
            v.lifecycle
        )));
    }
    Ok((run, result))
}

/// `activate` measured the job ready through `endpoint`, at `path` (empty for a tcp probe).
fn ready(ctx: &Ctx, activated: &Value, endpoint: &str, path: &str) -> R {
    ctx.check(
        activated.pointer("/ready").and_then(Value::as_bool) == Some(true),
        || format!("activate did not measure the job ready: {activated}"),
    )?;
    ctx.check(
        activated
            .pointer("/readiness/endpoint")
            .and_then(Value::as_str)
            == Some(endpoint)
            && activated.pointer("/readiness/path").and_then(Value::as_str) == Some(path),
        || format!("the readiness was not measured through {endpoint} at {path:?}: {activated}"),
    )
}

/// GET `/` through the declared ingress on host loopback, as any host client would.
fn fetch(ic: &dyn IngressControl, within: Duration) -> Result<String, String> {
    let addr = ic.host_addr();
    let deadline = Instant::now() + within;
    let mut c = TcpStream::connect_timeout(&addr, within).map_err(|e| format!("connect: {e}"))?;
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    c.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
    c.set_write_timeout(Some(left)).map_err(|e| e.to_string())?;
    c.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .map_err(|e| format!("write: {e}"))?;
    let mut out = Vec::new();
    c.read_to_end(&mut out).map_err(|e| format!("read: {e}"))?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Stop and remove, whatever the case found.
fn end(ctx: &Ctx, run: &Running) {
    let _ = ctx.backend.submit(&env(
        &run.session,
        &run.scope,
        None,
        Some(&run.inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let _ = ctx.backend.submit(&env(
        &run.session,
        &run.scope,
        None,
        Some(&run.inc),
        Mutation::Remove,
    ));
}
