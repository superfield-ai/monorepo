/// Print a revocation report with each kind of target on its own line.
/// Returns true when nothing is outstanding.
fn print_revocation_report(r: &forge_core::revocation::Report) -> bool {
    let line = |label: &str, v: &[String]| {
        if !v.is_empty() {
            println!("  {label}: {}", v.join(", "));
        }
    };
    println!("revocation {} (generation {})", r.id, r.generation);
    line("acknowledged", &r.acknowledged);
    line("unreachable (pending, not revoked)", &r.unreachable);
    line("failed (not revoked)", &r.failed);
    line("pending (not heard from)", &r.pending);
    line("lease expired (contained, not acknowledged)", &r.lease_expired);
    if r.complete() {
        println!("complete");
    } else {
        println!("INCOMPLETE: revocation is not confirmed everywhere");
    }
    r.complete()
}

/// `forgectl node revoke`: the operator surface over `forge_core::revocation`.
fn revoke_command(
    store: &std::path::Path,
    action: crate::RevokeAction,
    signer: &forge_core::node::Signer,
) -> CommandOutcome {
    use crate::RevokeAction as A;
    use forge_core::revocation as rv;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let fail = |why: String| {
        eprintln!("Error: {why}");
        CommandOutcome::failed()
    };
    let status = |id: &str| match rv::report(store, id, now) {
        Ok(r) => {
            if print_revocation_report(&r) {
                CommandOutcome::ok()
            } else {
                CommandOutcome::failed()
            }
        }
        Err(why) => fail(why),
    };
    let record = |id: &str, node: &str, outcome: rv::Outcome| {
        match rv::record_outcome(store, id, node, outcome, signer) {
            Ok(state) => {
                println!("{node}: {state:?}");
                status(id)
            }
            Err(why) => fail(why),
        }
    };
    match action {
        A::Issue { kind, subject, reason, lease_secs, targets } => {
            match rv::issue(
                store,
                &rv::IssueSpec {
                    kind: &kind,
                    subject: &subject,
                    reason: &reason,
                    lease_secs,
                    extra_targets: &targets,
                },
                now,
                signer,
            ) {
                Ok(r) => {
                    println!(
                        "Issued {} (generation {}) for {} {} to {} node(s). Nothing is acknowledged yet.",
                        r.id,
                        r.generation,
                        r.kind,
                        r.subject,
                        r.targets.len()
                    );
                    CommandOutcome::ok()
                }
                Err(why) => fail(why),
            }
        }
        A::Status { id } => status(&id),
        A::List => match rv::list(store) {
            Ok(all) => {
                for r in &all {
                    let done = rv::report(store, &r.id, now).map(|x| x.complete()).unwrap_or(false);
                    println!(
                        "{} generation {} {} {}: {}",
                        r.id,
                        r.generation,
                        r.kind,
                        r.subject,
                        if done { "complete" } else { "INCOMPLETE" }
                    );
                }
                CommandOutcome::ok()
            }
            Err(why) => fail(why),
        },
        A::Ack { id, node, applied_generation, sessions_revoked, runs_cancelled, not_denied } => {
            record(
                &id,
                &node,
                rv::Outcome::Acked(rv::Ack {
                    applied_generation,
                    denied_new_use: !not_denied,
                    sessions_revoked,
                    runs_cancelled,
                }),
            )
        }
        A::Unreachable { id, node, detail } => record(&id, &node, rv::Outcome::Unreachable(detail)),
        A::Fail { id, node, detail } => record(&id, &node, rv::Outcome::Failed(detail)),
        A::Deliver { id, addrs, key_file } => {
            let t = match net_transport(&addrs, &key_file) {
                Ok(t) => t,
                Err(why) => return fail(why),
            };
            let rec = match rv::read(store, &id) {
                Ok(r) => r,
                Err(why) => return fail(why),
            };
            if let Some(secs) = rec.lease_secs {
                for tg in rec.targets.iter().filter(|t| t.state != rv::TargetState::Acknowledged) {
                    let req = forge_core::revocation_net::Request::Lease {
                        kind: rec.kind.clone(),
                        subject: rec.subject.clone(),
                        secs,
                    };
                    match t.request(&tg.node, &req) {
                        Ok(forge_core::revocation_net::Reply::Done) => {
                            println!("{}: lease of {secs}s set", tg.node)
                        }
                        Ok(_) | Err(_) => println!("{}: lease not set", tg.node),
                    }
                }
            }
            match rv::fan_out(store, &id, &t, now, signer) {
                Ok(r) => {
                    if print_revocation_report(&r) {
                        CommandOutcome::ok()
                    } else {
                        CommandOutcome::failed()
                    }
                }
                Err(why) => fail(why),
            }
        }
        A::Lease { kind, subject, lease_secs, renew, addrs, key_file } => {
            let t = match net_transport(&addrs, &key_file) {
                Ok(t) => t,
                Err(why) => return fail(why),
            };
            let mut all_ok = !addrs.is_empty();
            for node in t.addrs.keys() {
                let (kind, subject, secs) = (kind.clone(), subject.clone(), lease_secs);
                let req = if renew {
                    forge_core::revocation_net::Request::Checkin { kind, subject, secs }
                } else {
                    forge_core::revocation_net::Request::Lease { kind, subject, secs }
                };
                match t.request(node, &req) {
                    Ok(forge_core::revocation_net::Reply::Done) => println!("{node}: ok"),
                    Ok(forge_core::revocation_net::Reply::Refused { reason }) => {
                        all_ok = false;
                        println!("{node}: refused: {reason}");
                    }
                    Ok(_) => {
                        all_ok = false;
                        println!("{node}: unexpected answer");
                    }
                    Err(rv::DeliverError::Unreachable(w)) | Err(rv::DeliverError::Failed(w)) => {
                        all_ok = false;
                        println!("{node}: {w}");
                    }
                }
            }
            if all_ok {
                CommandOutcome::ok()
            } else {
                CommandOutcome::failed()
            }
        }
        A::Install { node } => match rv::install_latest(store, &node, signer) {
            Ok(g) => {
                println!("{node} installed revocation generation {g}.");
                CommandOutcome::ok()
            }
            Err(why) => fail(why),
        },
        A::Gate { node, kind, subject } => match rv::material_gate(store, &node, &kind, &subject) {
            Ok(()) => {
                println!("{node} may receive {kind} {subject}.");
                CommandOutcome::ok()
            }
            Err(why) => {
                println!("Refused: {why}");
                CommandOutcome::refused()
            }
        },
    }
}

/// The network transport for `node revoke deliver` and `lease`: `node=host:port`
/// pairs plus the shared key. Nothing is sent but the order or lease request.
fn net_transport(
    addrs: &[String],
    key_file: &std::path::Path,
) -> Result<forge_core::revocation_net::NetTransport, String> {
    let mut map = std::collections::BTreeMap::new();
    for a in addrs {
        let (node, addr) = a
            .split_once('=')
            .filter(|(n, h)| !n.is_empty() && !h.is_empty())
            .ok_or_else(|| format!("--addr {a:?} is not node=host:port"))?;
        map.insert(node.to_string(), addr.to_string());
    }
    let key = forge_core::revocation_net::read_key(key_file)?;
    Ok(forge_core::revocation_net::NetTransport::new(map, key))
}
