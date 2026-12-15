//! Case bodies for the catalog rows `networking-declared-paths-and-denials` and
//! `storage-volumes-and-writer-fencing` (feature
//! `fastenv-native-service-case-bodies-network-and-volumes`).
//!
//! Both run against any provider through its `Backend`. The `Native` provider
//! (`native.rs`) is the one they are written for: the version 1 wire client
//! against a real throwaway server at grant tier.
//!
//! Networking. Every denial the row names that a caller can ask for is asked
//! for, and each must be refused by field before any side effect: an
//! undeclared egress endpoint, a raw address, an undeclared ingress endpoint, a
//! readiness probe on no declared health endpoint, and an ungranted telemetry
//! destination. A declared endpoint must be admitted. Completing a path needs a
//! program in the job that opens a connection through the relay and a far end
//! whose record can be read: a harness that serves [`NetworkControl`] declares
//! one egress endpoint and runs its far end, and the case completes that path
//! both ways. Without one the case says exactly what is missing instead of
//! passing it.
//!
//! [`NetworkControl`]: super::super::NetworkControl
//!
//! Volumes. The operator provisions a volume for the case's scope through the
//! harness's [`VolumeControl`]. The case then reads the server's own fence
//! record after every step: one exclusive writer attached at `prepare`, the
//! fence generation advanced, a contending writer refused while it is live, a
//! second prepare and a foreign scope refused without attaching anything, and
//! the next writer admitted only once the first is proven terminated.
//!
//! Canonical documents: the Networking and Storage rows of
//! `docs/technical/runtime-architecture/11-testing.md`, and "Conformance suite"
//! in `crates/fastenv/docs/service-seam.md`.

use std::time::{Duration, Instant};

use super::super::VolumeControl;
use super::*;

/// Bounded limits, so a server that admits only bounded workloads prepares the job.
fn bounded(ctx: &Ctx, mut s: ServiceSpec) -> ServiceSpec {
    s.limits = Limits {
        memory_bytes: Some(64 << 20),
        cpus: Some(0.25),
        pids: Some(32),
        // A disk bound only where the provider declares one: asking one that declares none is refused.
        disk_bytes: ctx.caps.disk.map(|_| 1 << 20),
        wall_clock_secs: None,
    };
    s
}

/// True when the provider holds no service for `scope`: a refused create left nothing behind.
fn absent(ctx: &Ctx, scope: &Scope) -> bool {
    match ctx.backend.snapshot(scope) {
        Ok(s) => !s.services.iter().any(|v| &v.scope == scope),
        Err(_) => true,
    }
}

// ---- networking ---------------------------------------------------------------------------------

pub(super) fn declared_paths_and_denials(ctx: &Ctx) -> R {
    let s = session();
    // Positive control: the same spec with no network at all is admitted.
    let control = new_scope("net");
    submit(
        ctx,
        &env(
            &s,
            &control,
            None,
            None,
            Mutation::Create {
                spec: bounded(ctx, spec(ctx, "/bin/net")),
            },
        ),
    )?;

    let undeclared = format!("undeclared-{}", &uuid()[..8]);
    let mut denials: Vec<(&str, ServiceSpec, &str)> = Vec::new();
    let mut s1 = bounded(ctx, spec(ctx, "/bin/net"));
    s1.network.egress = vec![undeclared.clone()];
    denials.push(("an undeclared egress endpoint", s1, "network.egress"));
    // A raw address is never a declared endpoint (TEST-NET-3, never routed).
    let mut s2 = bounded(ctx, spec(ctx, "/bin/net"));
    s2.network.egress = vec!["203.0.113.7:443".into()];
    denials.push(("a raw peer address", s2, "network.egress"));
    let mut s3 = bounded(ctx, spec(ctx, "/bin/net"));
    s3.network.ingress = vec![undeclared.clone()];
    denials.push(("an undeclared ingress endpoint", s3, "network.ingress"));
    if ctx.caps.health_endpoints.is_empty() {
        let mut s4 = bounded(ctx, spec(ctx, "/bin/net"));
        s4.readiness = Some(ReadinessProbe::Tcp {
            port: 18080,
            deadline_secs: None,
        });
        denials.push((
            "a readiness probe on no declared health endpoint",
            s4,
            "readiness",
        ));
    }
    if !ctx.caps.egress_endpoints.iter().any(|e| e == "collector") {
        let mut s5 = bounded(ctx, spec(ctx, "/bin/net"));
        s5.network.egress = vec!["collector".into()];
        denials.push(("an ungranted telemetry destination", s5, "network.egress"));
    }
    for (what, sp, field) in denials {
        let scope = new_scope("net-deny");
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

    // Every endpoint the provider declares is admitted by name.
    let declared: Vec<(String, bool)> = ctx
        .caps
        .egress_endpoints
        .iter()
        .map(|e| (e.clone(), true))
        .chain(
            ctx.caps
                .ingress_endpoints
                .iter()
                .map(|e| (e.clone(), false)),
        )
        .collect();
    for (name, egress) in &declared {
        let mut sp = bounded(ctx, spec(ctx, "/bin/net"));
        if *egress {
            sp.network.egress = vec![name.clone()];
        } else {
            sp.network.ingress = vec![name.clone()];
        }
        submit(
            ctx,
            &env(
                &s,
                &new_scope("net-ok"),
                None,
                None,
                Mutation::Create { spec: sp },
            ),
        )?;
    }

    // The denials held. Completing a path needs traffic from inside the job.
    if let Some(nc) = ctx.network {
        return complete_declared_path(ctx, nc);
    }
    let missing = if declared.is_empty() {
        "the server under test declares no relay table: its capabilities list no egress, ingress or health endpoint \
         (the operator config and the throwaway integrations name no relay section), so no worker, API, database, \
         collector or ingress path can be completed, and the job's scratch root holds no program that could open a \
         connection through one. The undeclared egress, raw address, ingress, readiness and telemetry denials ran \
         against the server and held"
            .to_owned()
    } else {
        format!(
            "the declared endpoints {:?} were admitted, but the job's scratch root holds no program that opens a \
             connection through the relay, so path completion and the relay's own address and peer denials are not \
             observed. The undeclared egress, raw address, ingress, readiness and telemetry denials ran against the \
             server and held",
            declared.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()
        )
    };
    Err(CaseError::NotObservable(missing))
}

/// Complete one declared egress path end to end. A job granted the harness's
/// endpoint sends a fresh token through it, reads the far end's reply and
/// sends that back on the same connection. The far end's own record must hold
/// both lines in that order: the bytes crossed the relay both ways, to the
/// declared destination and to nothing a caller named.
fn complete_declared_path(ctx: &Ctx, nc: &dyn super::super::NetworkControl) -> R {
    let name = nc.endpoint();
    ctx.check(ctx.caps.egress_endpoints.contains(&name), || {
        format!(
            "the harness's endpoint {name} is not among the declared egress endpoints {:?}",
            ctx.caps.egress_endpoints
        )
    })?;
    let token = format!("path-{}", &uuid()[..12]);
    let mut sp = bounded(ctx, spec(ctx, "/bin/net-path"));
    sp.command = nc.client_argv(&token);
    sp.network.egress = vec![name.clone()];
    let run = start_with(ctx, "net-path", sp)?;
    let reply = nc.reply_to(&token);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = nc.received();
    while !seen.iter().any(|l| l == &reply) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        seen = nc.received();
    }
    let _ = ctx.backend.submit(&env(
        &run.session,
        &run.scope,
        None,
        Some(&run.inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let sent = seen.iter().position(|l| l == &token);
    let back = seen.iter().position(|l| l == &reply);
    ctx.check(sent.is_some(), || {
        format!("the job's token {token} never reached the far end of {name} through the relay: it received {seen:?}")
    })?;
    ctx.check(matches!((sent, back), (Some(a), Some(b)) if a < b), || {
        format!("the far end's reply to {token} never came back through {name} and out again: it received {seen:?}")
    })?;
    Ok(())
}

// ---- volumes and writer fencing -----------------------------------------------------------------

fn fence(vc: &dyn VolumeControl, name: &str) -> Result<(u64, Vec<String>), CaseError> {
    vc.writers(name)
        .map_err(|e| CaseError::Fail(format!("the fence record of {name} cannot be read: {e}")))
}

/// Wait for the fence to show no writer: a writer detaches once its exit is proven.
fn until_detached(vc: &dyn VolumeControl, name: &str) -> Result<(u64, Vec<String>), CaseError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let f = fence(vc, name)?;
        if f.1.is_empty() || Instant::now() >= deadline {
            return Ok(f);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `r` did not succeed: a refusal, or a failed operation.
fn not_succeeded(r: &Result<Operation, BackendError>) -> bool {
    match r {
        Ok(op) => !op.is_succeeded(),
        Err(_) => true,
    }
}

pub(super) fn volumes_and_writer_fencing(ctx: &Ctx) -> R {
    let vc = ctx.volumes()?;
    let s = session();
    let scope = new_scope("vol");
    let name = vc
        .provision(&scope)
        .map_err(|e| CaseError::Fail(format!("the operator could not provision a volume: {e}")))?;
    let (g0, w0) = fence(vc, &name)?;
    ctx.check(w0.is_empty(), || {
        format!("a fresh volume already has writers {w0:?}")
    })?;

    let mut sp = bounded(ctx, spec(ctx, "/bin/vol"));
    sp.volumes = vec![VolumeMount {
        name: name.clone(),
        path: "/data".into(),
        read_only: false,
        before_service: None,
    }];
    submit(
        ctx,
        &env(
            &s,
            &scope,
            None,
            None,
            Mutation::Create { spec: sp.clone() },
        ),
    )?;
    submit(ctx, &env(&s, &scope, Some(1), None, Mutation::Prepare))?;
    let a = view(ctx, &scope)?
        .incarnation
        .ok_or_else(|| CaseError::Fail("prepare produced no incarnation".into()))?;
    let (g1, w1) = fence(vc, &name)?;
    ctx.check(w1 == [a.to_string()], || {
        format!("after prepare the writers are {w1:?}, not [{a}]")
    })?;
    ctx.check(g1 == g0 + 1, || {
        format!("attaching the writer moved the fence from {g0} to {g1}, not by one")
    })?;

    // A second exclusive writer from the volume's own scope, while the first is live, is fenced.
    let contended = vc.contend(&name, &scope);
    ctx.check(
        matches!(&contended, Err(why) if why.contains("writer-attached")),
        || {
            format!(
                "a second exclusive writer of {name} was admitted while {a} is live: {contended:?}"
            )
        },
    )?;
    let after = fence(vc, &name)?;
    ctx.check(after == (g1, vec![a.to_string()]), || {
        format!("a refused contender changed the fence to {after:?}")
    })?;

    // A second prepare of the same scope attaches nothing.
    let again = ctx
        .backend
        .submit(&env(&s, &scope, Some(1), None, Mutation::Prepare));
    ctx.check(not_succeeded(&again), || {
        format!("a second live prepare succeeded: {again:?}")
    })?;
    let after = fence(vc, &name)?;
    ctx.check(after == (g1, vec![a.to_string()]), || {
        format!("a refused second prepare changed the fence to {after:?}")
    })?;

    // A writer from another service scope naming the volume is refused by name.
    let foreign = new_scope("vol-foreign");
    submit(
        ctx,
        &env(
            &s,
            &foreign,
            None,
            None,
            Mutation::Create { spec: sp.clone() },
        ),
    )?;
    let r = ctx
        .backend
        .submit(&env(&s, &foreign, Some(1), None, Mutation::Prepare));
    ctx.check(
        matches!(&r, Err(BackendError::Refused(x)) if x.reason.contains("foreign")),
        || format!("a writer from another scope was not refused as foreign: {r:?}"),
    )?;
    let after = fence(vc, &name)?;
    ctx.check(after == (g1, vec![a.to_string()]), || {
        format!("a refused foreign writer changed the fence to {after:?}")
    })?;

    // Stopping the first writer proves it over, and it detaches. The fence does not move.
    submit(
        ctx,
        &env(&s, &scope, None, Some(&a), Mutation::Stop { grace_secs: 1 }),
    )?;
    let after = until_detached(vc, &name)?;
    ctx.check(after == (g1, vec![]), || {
        format!("after {a} was stopped the fence is {after:?}, not ({g1}, [])")
    })?;

    // The next writer is admitted, the fence advances, and the writer is current at activation.
    submit(ctx, &env(&s, &scope, Some(1), None, Mutation::Prepare))?;
    let b = view(ctx, &scope)?
        .incarnation
        .ok_or_else(|| CaseError::Fail("the second prepare produced no incarnation".into()))?;
    ctx.check(b != a, || "an incarnation ID was reused".into())?;
    let (g2, w2) = fence(vc, &name)?;
    ctx.check(w2 == [b.to_string()] && g2 == g1 + 1, || {
        format!(
            "after the next prepare the fence is ({g2}, {w2:?}), not ({}, [{b}])",
            g1 + 1
        )
    })?;
    submit(ctx, &env(&s, &scope, Some(1), Some(&b), Mutation::Activate))?;
    // The writer's exit, its own or the stop's, is proven, so it detaches.
    let _ = ctx.backend.submit(&env(
        &s,
        &scope,
        None,
        Some(&b),
        Mutation::Stop { grace_secs: 1 },
    ));
    let after = until_detached(vc, &name)?;
    ctx.check(after == (g2, vec![]), || {
        format!("after {b} ended the fence is {after:?}, not ({g2}, [])")
    })?;
    Ok(())
}
