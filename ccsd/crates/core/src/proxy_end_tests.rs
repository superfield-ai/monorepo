//! A failed reauthorization that ends a request leaves a record (ADR 0010,
//! feature `ccsd-owed-records-on-every-fault-exit`). A child of the proxy
//! tests, whose fixtures it uses.

use super::*;

/// A runtime, a bound session and one authorized request of it.
fn open_stream(e: &Env) -> (Runtime, [u8; 16], [u8; 32]) {
    let rt = stocked(e);
    let id = bound(e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    let a = rt
        .authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(e, 1),
        )
        .unwrap();
    (rt, id, a.request_hash)
}

fn records(e: &Env) -> Vec<audit::AuditRecord> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
        if let Some(a) = a {
            out.push(audit::AuditRecord::decode(&a.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    out
}

/// Action, outcome and detail of each record after the first `before`.
fn since(e: &Env, before: usize) -> Vec<(u8, u16, [u8; 32])> {
    records(e)[before..]
        .iter()
        .map(|r| (r.action, r.outcome, r.detail))
        .collect()
}

const FAULT: (u8, u16, [u8; 32]) = (AuditAction::JournalFault as u8, 125, [0; 32]);

fn end_record(outcome: u16, hash: [u8; 32]) -> (u8, u16, [u8; 32]) {
    (AuditAction::ProxyReauth as u8, outcome, hash)
}

fn reauth(e: &Env, rt: &Runtime, id: [u8; 16], hash: [u8; 32]) -> Option<Refusal> {
    rt.reauthorize_proxy_stream(BROKER, id, hash, live(e, 1))
        .err()
}

/// A refused prepare while every write fails: the runtime is then faulted.
fn fault(rt: &Runtime) {
    audit_fault(rt).store(true, Ordering::SeqCst);
    assert_eq!(
        rt.prepare_session(OTHER, ids(9), sess_req()).err(),
        Some(Refusal::JournalFault)
    );
}

/// The journal writes again: one call records the failure and what is owed.
fn heal(rt: &Runtime) {
    audit_fault(rt).store(false, Ordering::SeqCst);
    rt.require_recorded().unwrap();
    rt.verify_audit().unwrap();
}

#[test]
fn a_stream_ended_by_a_reauthorization_the_journal_cannot_record_owes_its_record() {
    // The reauthorization's own record fails, or the fault came before it.
    for faulted_before in [false, true] {
        let e = env();
        let (rt, id, hash) = open_stream(&e);
        if faulted_before {
            fault(&rt);
        }
        audit_fault(&rt).store(true, Ordering::SeqCst);
        let before = records(&e).len();
        assert_eq!(reauth(&e, &rt, id, hash), Some(Refusal::JournalFault));
        assert_eq!(records(&e).len(), before);
        assert!(rt.inner.lock().unwrap().proxy_uses.is_empty());
        heal(&rt);
        assert_eq!(
            since(&e, before),
            [FAULT, end_record(125, hash)],
            "faulted before: {faulted_before}"
        );
        // Ended for good.
        assert_eq!(
            reauth(&e, &rt, id, hash),
            Some(Refusal::Proxy(ProxyFault::UnknownRequest))
        );
    }
}

#[test]
fn a_stream_ended_by_a_refusal_with_no_record_of_its_own_leaves_one() {
    let e = env();
    let (rt, id, hash) = open_stream(&e);
    let before = records(&e).len();
    e.time.fetch_sub(1, Ordering::SeqCst);
    assert_eq!(reauth(&e, &rt, id, hash), Some(Refusal::ClockRollback));
    assert_eq!(
        since(&e, before),
        [end_record(refusal_code(&Refusal::ClockRollback), hash)]
    );
}

#[test]
fn a_stream_ended_by_a_recorded_refusal_leaves_that_one_record() {
    let e = env();
    let (rt, id, hash) = open_stream(&e);
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    let before = records(&e).len();
    assert_eq!(reauth(&e, &rt, id, hash), Some(Refusal::Denied));
    assert_eq!(
        since(&e, before),
        [end_record(refusal_code(&Refusal::Denied), [0; 32])]
    );
}

/// ADR 0010: a failed fsync cannot be recorded in this process, so it stays
/// closed: no later call is answered.
#[test]
fn a_reauthorization_whose_fsync_fails_leaves_the_runtime_closed() {
    let e = env();
    let (rt, id, hash) = open_stream(&e);
    rt.journal_fail_syncs().store(true, Ordering::SeqCst);
    assert_eq!(reauth(&e, &rt, id, hash), Some(Refusal::JournalFault));
    rt.journal_fail_syncs().store(false, Ordering::SeqCst);
    assert_eq!(reauth(&e, &rt, id, hash), Some(Refusal::JournalFault));
    assert_eq!(rt.require_recorded(), Err(Refusal::JournalFault));
}

/// A database reauthorization names database connections only.
#[test]
fn a_database_reauthorization_under_a_fault_leaves_an_http_stream_alone() {
    let e = env();
    let (rt, id, hash) = open_stream(&e);
    fault(&rt);
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, id, hash, live(&e, 1))
            .err(),
        Some(Refusal::JournalFault)
    );
    assert_eq!(rt.inner.lock().unwrap().proxy_uses.len(), 1);
}

/// A database connection keeps its window under a journal fault, so the broker
/// may retry. One that ends there, or past the window, is recorded.
#[test]
fn a_database_connection_a_failed_reauthorization_ends_is_recorded() {
    for past_window in [false, true] {
        let e = env();
        let (rt, id, hash) = open_stream(&e);
        // The fixtures hold an HTTP provider: the journal check runs before
        // any check of the provider.
        rt.inner
            .lock()
            .unwrap()
            .proxy_uses
            .get_mut(&(id, hash))
            .unwrap()
            .kind = GateKind::Postgres;
        fault(&rt);
        if past_window {
            e.advance(STREAM_REAUTH_SECS);
        }
        let before = records(&e).len();
        assert_eq!(
            rt.reauthorize_db_connection(BROKER, id, hash, live(&e, 1))
                .err(),
            Some(Refusal::JournalFault)
        );
        assert_eq!(
            rt.inner.lock().unwrap().proxy_uses.len(),
            usize::from(!past_window)
        );
        rt.end_db_connection(BROKER, id, hash);
        heal(&rt);
        assert_eq!(
            since(&e, before),
            [FAULT, end_record(125, hash)],
            "past the window: {past_window}"
        );
    }
}
