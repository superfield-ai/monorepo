//! Workload session tests: inactive sessions, digest binding, constrained
//! renewal, expiry persistence and conservative restart.
//!
//! Honest scope: fixtures only. Sessions carry random IDs and synthetic
//! digests, the clock is a test counter, and there is no fastenv, no lifecycle
//! watcher, no real provider and no real credential. Provenance of the binding
//! evidence is the caller's duty, so these tests pass what a watcher would.
//! Developer-host evidence, advisory.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn set_time(&self, t: u64) {
        self.time.store(t, Ordering::SeqCst);
    }

    fn fresh(&self) -> Runtime {
        self.fresh_with(60)
    }

    fn fresh_with(&self, max_local: u64) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        rt.apply_policy(ADMIN, &std_policy(1, max_local).encode())
            .unwrap();
        rt
    }
}

fn std_policy(epoch: u64, max_local: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(max_local),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )]);
    p.policy_epoch = epoch;
    p
}

fn ids(n: u8, deadline: Option<u64>) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: deadline,
    }
}

fn req(secs: u64) -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = secs;
    r
}

fn evidence(e: &Env, n: u8) -> Evidence {
    Evidence {
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        service_id: [n; 16],
        digest: [n + 7; 32],
        observed_at: e.now(),
    }
}

fn presence(e: &Env, n: u8) -> Presence {
    Presence {
        incarnation_id: [n + 100; 16],
        service_id: [n; 16],
        digest: [n + 7; 32],
        observed_at: e.now(),
    }
}

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

fn prepared(_e: &Env, rt: &Runtime, n: u8, deadline: Option<u64>) -> [u8; 16] {
    rt.prepare_session(APP, ids(n, deadline), req(60)).unwrap()
}

fn bound(e: &Env, rt: &Runtime, n: u8, deadline: Option<u64>) -> [u8; 16] {
    let id = prepared(e, rt, n, deadline);
    rt.bind_session(APP, id, evidence(e, n)).unwrap();
    id
}

// ---- inactive sessions --------------------------------------------------------

#[test]
fn an_inactive_session_denies_every_use_and_is_never_extended() {
    let e = env();
    let rt = e.fresh();
    let id = prepared(&e, &rt, 1, None);
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Inactive);
    assert_eq!(v.local_expires_at, e.now() + 60);
    // Use and renewal are both refused while inactive.
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Replay));
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::NotRenewable)
    );
    // Waiting cannot stretch the first window: the deadline did not move.
    assert_eq!(rt.session_view(APP, id).unwrap().local_expires_at, 1_060);
    e.advance(40);
    assert_eq!(rt.session_view(APP, id).unwrap().local, LocalState::Expired);
    assert_eq!(
        rt.bind_session(APP, id, evidence(&e, 1)),
        Err(Refusal::Expired)
    );
}

#[test]
fn binding_needs_the_principal_service_digest_and_a_fresh_nonce() {
    let e = env();
    let rt = e.fresh();
    // No digest is refused at prepare.
    let mut none = ids(1, None);
    none.digest = [0; 32];
    assert_eq!(
        rt.prepare_session(APP, none, req(60)),
        Err(Refusal::BindingMismatch)
    );
    let id = prepared(&e, &rt, 1, None);
    // Wrong service, wrong digest, wrong nonce, wrong incarnation.
    let mut bad = evidence(&e, 1);
    bad.service_id = [99; 16];
    assert_eq!(rt.bind_session(APP, id, bad), Err(Refusal::BindingMismatch));
    let mut bad = evidence(&e, 1);
    bad.digest = [99; 32];
    assert_eq!(rt.bind_session(APP, id, bad), Err(Refusal::BindingMismatch));
    let mut bad = evidence(&e, 1);
    bad.nonce = [0; 16];
    assert_eq!(
        rt.bind_session(APP, id, bad),
        Err(Refusal::IncarnationMismatch)
    );
    // Another principal sees nothing.
    assert_eq!(
        rt.bind_session(4242, id, evidence(&e, 1)),
        Err(Refusal::UnknownSession)
    );
    // None of the refusals bound it.
    assert_eq!(
        rt.session_view(APP, id).unwrap().local,
        LocalState::Inactive
    );
    rt.bind_session(APP, id, evidence(&e, 1)).unwrap();
    // A nonce is single use, also across a second session.
    assert_eq!(
        rt.prepare_session(APP, ids(1, None), req(60)),
        Err(Refusal::Replay)
    );
}

// ---- renewal ---------------------------------------------------------------------

#[test]
fn renewal_every_twenty_seconds_keeps_a_long_running_workload_alive() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    let start = e.now();
    for _ in 0..30 {
        e.advance(20);
        let r = rt.renew_session(APP, id, presence(&e, 1)).unwrap();
        assert_eq!(r.expires_at, e.now() + 60, "never more than one window");
        rt.authorize_use(APP, id, live(&e, 1)).unwrap();
    }
    // Ten minutes in, still only one window of authority is ever outstanding.
    assert_eq!(e.now(), start + 600);
    assert_eq!(rt.session_view(APP, id).unwrap().local, LocalState::Active);
    // Missing the next renewal closes local authority at expiry.
    e.advance(59);
    rt.authorize_use(APP, id, live(&e, 1)).unwrap();
    e.advance(1);
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::Expired)
    );
    rt.verify_audit().unwrap();
}

#[test]
fn renewal_is_spaced_and_cannot_be_stacked() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    // Right after creation, and at 19 seconds: too early.
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::RenewTooEarly)
    );
    e.advance(19);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::RenewTooEarly)
    );
    e.advance(1);
    rt.renew_session(APP, id, presence(&e, 1)).unwrap();
    // Twice in a row, the second adds nothing.
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::RenewTooEarly)
    );
    e.advance(19);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::RenewTooEarly)
    );
    assert_eq!(rt.session_view(APP, id).unwrap().local_expires_at, 1_080);
}

#[test]
fn renewal_needs_fresh_matching_evidence_and_the_owner() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    e.advance(20);
    let mut p = presence(&e, 1);
    p.incarnation_id = [0; 16];
    assert_eq!(
        rt.renew_session(APP, id, p),
        Err(Refusal::IncarnationMismatch)
    );
    let mut p = presence(&e, 1);
    p.service_id = [0; 16];
    assert_eq!(rt.renew_session(APP, id, p), Err(Refusal::BindingMismatch));
    let mut p = presence(&e, 1);
    p.digest = [0; 32];
    assert_eq!(rt.renew_session(APP, id, p), Err(Refusal::BindingMismatch));
    let mut p = presence(&e, 1);
    p.observed_at = e.now() - 6;
    assert_eq!(rt.renew_session(APP, id, p), Err(Refusal::StaleLiveness));
    let mut p = presence(&e, 1);
    p.observed_at = e.now() + 1;
    assert_eq!(rt.renew_session(APP, id, p), Err(Refusal::StaleLiveness));
    assert_eq!(
        rt.renew_session(4242, id, presence(&e, 1)),
        Err(Refusal::UnknownSession)
    );
    assert_eq!(
        rt.renew_session(APP, [7; 16], presence(&e, 1)),
        Err(Refusal::UnknownSession)
    );
    // No refusal moved the deadline.
    assert_eq!(rt.session_view(APP, id).unwrap().local_expires_at, 1_060);
    rt.renew_session(APP, id, presence(&e, 1)).unwrap();
}

#[test]
fn the_job_deadline_caps_prepare_and_every_renewal() {
    let e = env();
    let rt = e.fresh();
    // A deadline in the past or now is refused at prepare.
    assert_eq!(
        rt.prepare_session(APP, ids(9, Some(e.now())), req(60)),
        Err(Refusal::Expired)
    );
    // A deadline inside the window shortens the first window.
    let short = bound(&e, &rt, 2, Some(e.now() + 15));
    assert_eq!(rt.session_view(APP, short).unwrap().local_expires_at, 1_015);
    // A deadline beyond the window caps the renewals.
    let id = bound(&e, &rt, 1, Some(e.now() + 90));
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1))
            .unwrap()
            .expires_at,
        1_080
    );
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1))
            .unwrap()
            .expires_at,
        1_090
    );
    // At the deadline there is nothing later to give.
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::NotRenewable)
    );
    assert!(rt.authorize_use(APP, id, live(&e, 1)).is_ok());
    e.advance(30);
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::Expired)
    );
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::Expired)
    );
}

#[test]
fn the_policy_window_caps_renewal_and_a_longer_request_is_refused() {
    let e = env();
    let rt = e.fresh_with(30);
    assert_eq!(
        rt.prepare_session(APP, ids(2, None), req(60)),
        Err(Refusal::Policy(Denial::LocalLifetime))
    );
    let id = rt.prepare_session(APP, ids(1, None), req(30)).unwrap();
    rt.bind_session(APP, id, evidence(&e, 1)).unwrap();
    e.advance(20);
    let r = rt.renew_session(APP, id, presence(&e, 1)).unwrap();
    assert_eq!(r.expires_at, e.now() + 30);
}

// ---- expiry, stale policy and denial are persisted and final ------------------

#[test]
fn an_expired_session_is_closed_in_the_journal_and_cannot_be_revived() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    e.advance(60);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::Expired)
    );
    // The expiry itself is journaled, not only derived from the clock.
    let expired_in_journal = |e: &Env| {
        let mut n = 0;
        crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |ev, _| {
            if matches!(
                ev,
                Event::SessionClosed {
                    reason: CloseReason::Expired,
                    ..
                }
            ) {
                n += 1;
            }
            Ok(())
        })
        .unwrap();
        n
    };
    assert_eq!(expired_in_journal(&e), 1);
    // Repeated events with fresh evidence change nothing.
    for _ in 0..3 {
        e.advance(1);
        assert_eq!(
            rt.renew_session(APP, id, presence(&e, 1)),
            Err(Refusal::Expired)
        );
        assert_eq!(
            rt.authorize_use(APP, id, live(&e, 1)),
            Err(Refusal::Expired)
        );
        assert_eq!(
            rt.bind_session(APP, id, evidence(&e, 1)),
            Err(Refusal::Expired)
        );
    }
    // A clock set back is refused as rollback.
    e.set_time(1_030);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::ClockRollback)
    );
    // The expiry survives a clean restart even on a clock set back.
    rt.shutdown_clean().unwrap();
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(report.state, State::Normal);
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Expired);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::ClockRollback)
    );
    e.set_time(1_100);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::Expired)
    );
    assert_eq!(expired_in_journal(&e), 1, "journaled once, not per event");
    rt.verify_audit().unwrap();
}

#[test]
fn the_sweep_persists_expiry_for_sessions_nobody_touches_again() {
    let e = env();
    let rt = e.fresh();
    let a = bound(&e, &rt, 1, None);
    let b = prepared(&e, &rt, 2, None);
    let c = bound(&e, &rt, 3, None);
    e.advance(20);
    rt.renew_session(APP, c, presence(&e, 3)).unwrap();
    e.advance(40);
    let mut closed = rt.expire_due().unwrap();
    closed.sort();
    let mut want = vec![a, b];
    want.sort();
    assert_eq!(closed, want);
    assert!(rt.expire_due().unwrap().is_empty());
    // The renewed one lives on, the others are final after a restart.
    rt.shutdown_clean().unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(rt.session_view(APP, a).unwrap().local, LocalState::Expired);
    assert_eq!(rt.session_view(APP, b).unwrap().local, LocalState::Expired);
    assert_eq!(rt.session_view(APP, c).unwrap().local, LocalState::Active);
    assert_eq!(rt.session_view(APP, c).unwrap().local_expires_at, 1_080);
}

#[test]
fn a_new_policy_epoch_strands_the_session_for_good() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    rt.apply_policy(ADMIN, &std_policy(2, 60).encode()).unwrap();
    assert!(rt.session_view(APP, id).unwrap().stale_policy);
    for _ in 0..3 {
        e.advance(5);
        assert_eq!(
            rt.renew_session(APP, id, presence(&e, 1)),
            Err(Refusal::StaleEpoch)
        );
        assert_eq!(
            rt.authorize_use(APP, id, live(&e, 1)),
            Err(Refusal::StaleEpoch)
        );
    }
    // A fresh session under the new epoch is the only way forward.
    e.advance(20);
    let n = rt.prepare_session(APP, ids(2, None), req(60)).unwrap();
    rt.bind_session(APP, n, evidence(&e, 2)).unwrap();
    e.advance(20);
    rt.renew_session(APP, n, presence(&e, 2)).unwrap();
}

#[test]
fn denial_stops_renewal_and_local_state_is_not_provider_state() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::Denied)
    );
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Denied);
    // No provider credential: nothing to confirm, and it says so.
    assert_eq!(v.provider, ProviderStatus::Unsupported);
    // A principal denial covers a session made later too.
    let other = bound(&e, &rt, 2, None);
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, other, presence(&e, 2)),
        Err(Refusal::Denied)
    );
    assert_eq!(
        rt.session_view(4242, id).unwrap_err(),
        Refusal::UnknownSession
    );
}

/// A binder may bind again after a renewal answers `Expired` or
/// `UnknownSession` (ADR 0035), so a revoked session must answer neither, a
/// restart included. The denial of `unjournaled` is only in the latch: its
/// close never reached the journal, and the restart invalidates it like any
/// open session.
#[test]
fn a_renewal_never_extends_a_revoked_session_and_a_restart_does_not_hide_the_denial() {
    let e = env();
    let rt = e.fresh();
    let by_session = bound(&e, &rt, 1, None);
    let by_lease = bound(&e, &rt, 2, None);
    let open = bound(&e, &rt, 3, None);
    let unjournaled = bound(&e, &rt, 4, None);
    let later = bound(&e, &rt, 5, None);
    rt.deny(RESPONDER, Scope::Session(by_session)).unwrap();
    rt.deny(RESPONDER, Scope::Lease(by_lease)).unwrap();
    e.advance(20);
    for (id, n) in [(by_session, 1), (by_lease, 2)] {
        assert_eq!(
            rt.renew_session(APP, id, presence(&e, n)),
            Err(Refusal::Denied)
        );
    }
    rt.journal_fail_appends().store(true, Ordering::SeqCst);
    let ack = rt.deny(RESPONDER, Scope::Session(unjournaled)).unwrap();
    assert_eq!(
        ack,
        DenialAck::Durable {
            journal_recorded: false
        }
    );
    drop(rt);
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert!(report.invalidated.contains(&unjournaled), "{report:?}");
    assert_eq!(
        rt.renew_session(APP, open, presence(&e, 3)),
        Err(Refusal::State(State::ReconcileRequired))
    );
    rt.confirm_reconcile(RESPONDER).unwrap();
    for (id, n) in [(by_session, 1), (by_lease, 2), (unjournaled, 4)] {
        e.advance(20);
        assert_eq!(
            rt.renew_session(APP, id, presence(&e, n)),
            Err(Refusal::Denied),
            "session {n}"
        );
    }
    // The control: the restart alone answers `UnknownSession`, until a denial
    // that comes after it covers the session.
    assert_eq!(
        rt.renew_session(APP, later, presence(&e, 5)),
        Err(Refusal::UnknownSession)
    );
    rt.deny(RESPONDER, Scope::Session(later)).unwrap();
    assert_eq!(
        rt.renew_session(APP, later, presence(&e, 5)),
        Err(Refusal::Denied)
    );
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    assert_eq!(
        rt.renew_session(APP, open, presence(&e, 3)),
        Err(Refusal::Denied)
    );
    // Another UID learns nothing.
    assert_eq!(
        rt.renew_session(4242, open, presence(&e, 3)),
        Err(Refusal::UnknownSession)
    );
    rt.verify_audit().unwrap();
}

// ---- restart -------------------------------------------------------------------------

#[test]
fn a_clean_restart_keeps_the_renewed_deadline_and_nothing_more() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, Some(e.now() + 500));
    e.advance(20);
    rt.renew_session(APP, id, presence(&e, 1)).unwrap();
    rt.shutdown_clean().unwrap();
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(report.state, State::Normal);
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!((v.local, v.local_expires_at), (LocalState::Active, 1_080));
    // Spacing restarts from the renewal time that was journaled.
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::RenewTooEarly)
    );
    e.advance(20);
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1))
            .unwrap()
            .expires_at,
        1_100
    );
}

#[test]
fn an_unclean_restart_invalidates_active_and_inactive_sessions_for_good() {
    let e = env();
    let rt = e.fresh();
    let active = bound(&e, &rt, 1, None);
    let inactive = prepared(&e, &rt, 2, None);
    e.advance(20);
    rt.renew_session(APP, active, presence(&e, 1)).unwrap();
    drop(rt);
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(report.state, State::ReconcileRequired);
    assert_eq!(report.invalidated.len(), 2);
    for (id, n) in [(active, 1), (inactive, 2)] {
        assert_eq!(
            rt.renew_session(APP, id, presence(&e, n)),
            Err(Refusal::State(State::ReconcileRequired))
        );
        assert_eq!(
            rt.session_view(APP, id).unwrap().local,
            LocalState::Invalidated
        );
    }
    // Confirming the reconcile revives nothing. With no denial, a renewal
    // answers that core holds no such session any more, and every use stays
    // denied.
    rt.confirm_reconcile(RESPONDER).unwrap();
    for (id, n) in [(active, 1), (inactive, 2)] {
        e.advance(20);
        assert_eq!(
            rt.renew_session(APP, id, presence(&e, n)),
            Err(Refusal::UnknownSession)
        );
        assert_eq!(
            rt.session_view(APP, id).unwrap().local,
            LocalState::Invalidated
        );
        assert_eq!(rt.authorize_use(APP, id, live(&e, n)), Err(Refusal::Denied));
        assert_eq!(
            rt.bind_session(APP, id, evidence(&e, n)),
            Err(Refusal::Denied)
        );
    }
    rt.verify_audit().unwrap();
}

#[test]
fn replay_refuses_a_journal_that_extends_what_it_may_not() {
    let rec = |deadline: u64, expiry: u64| SessionRecord {
        id: [1; 16],
        uid: APP,
        service_id: [2; 16],
        incarnation_id: [3; 16],
        nonce: [4; 16],
        policy_epoch: 1,
        created: 100,
        expiry,
        provider_credential: false,
        digest: [5; 32],
        job_deadline: deadline,
        window_secs: 60,
    };
    let start = |deadline: u64, bind: bool| {
        let mut r = Replay::new();
        r.apply(
            &Event::Bootstrap {
                store_id: STORE,
                incarnation: 1,
                time: 100,
            },
            None,
        )
        .unwrap();
        r.apply(&Event::SessionPrepared(rec(deadline, 160)), None)
            .unwrap();
        if bind {
            r.apply(
                &Event::SessionBound {
                    id: [1; 16],
                    time: 101,
                },
                None,
            )
            .unwrap();
        }
        r
    };
    let renew = |expiry: u64, time: u64| Event::SessionRenewed {
        id: [1; 16],
        expiry,
        time,
    };
    // Valid.
    assert!(start(0, true).apply(&renew(170, 120), None).is_ok());
    // Not bound, unknown, backwards, not extending, past the window, past the
    // deadline, after the old deadline already passed.
    assert!(start(0, false).apply(&renew(170, 120), None).is_err());
    assert!(Replay::new().apply(&renew(170, 120), None).is_err());
    assert!(start(0, true).apply(&renew(150, 120), None).is_err());
    assert!(start(0, true).apply(&renew(160, 120), None).is_err());
    assert!(start(0, true).apply(&renew(181, 120), None).is_err());
    assert!(start(165, true).apply(&renew(170, 120), None).is_err());
    assert!(start(0, true).apply(&renew(300, 170), None).is_err());
    // A closed (expired) session cannot be renewed in the journal either.
    let mut r = start(0, true);
    r.apply(
        &Event::SessionClosed {
            id: [1; 16],
            reason: CloseReason::Expired,
            time: 161,
        },
        None,
    )
    .unwrap();
    assert!(r.apply(&renew(220, 150), None).is_err());
    // Records the writer would never make are refused at replay.
    let mut r = Replay::new();
    r.apply(
        &Event::Bootstrap {
            store_id: STORE,
            incarnation: 1,
            time: 100,
        },
        None,
    )
    .unwrap();
    let mut no_digest = rec(0, 160);
    no_digest.digest = [0; 32];
    assert!(r.apply(&Event::SessionPrepared(no_digest), None).is_err());
    assert!(r
        .apply(&Event::SessionPrepared(rec(150, 160)), None)
        .is_err());
}

// ---- audit -----------------------------------------------------------------------------

#[test]
fn renewal_and_its_refusals_are_audited_with_distinct_outcomes_and_no_evidence() {
    let e = env();
    let rt = e.fresh();
    let id = bound(&e, &rt, 1, None);
    let before = rt.verify_audit().unwrap();
    assert_eq!(
        rt.renew_session(APP, id, presence(&e, 1)),
        Err(Refusal::RenewTooEarly)
    );
    e.advance(20);
    rt.renew_session(APP, id, presence(&e, 1)).unwrap();
    assert_eq!(rt.verify_audit().unwrap(), before + 2);
    let bytes = std::fs::read(e.dir.path().join("journal.log")).unwrap();
    // The digest and nonce are journaled once at prepare and never again by a
    // renewal: a renewal record holds only ids, an expiry and a time.
    let digest = [8u8; 32];
    let hits = bytes.windows(32).filter(|w| *w == digest).count();
    assert_eq!(hits, 1);
}

// ---- defeat runs -------------------------------------------------------------------------

/// With the lifecycle checks of renewal removed, an inactive, an expired and a
/// denied session are accepted again. The tests above are what detect it.
#[test]
fn defeat_run_without_renewal_checks_dead_sessions_come_back() {
    // Real code: all three are refused.
    let e = env();
    let rt = e.fresh();
    let inactive = prepared(&e, &rt, 1, None);
    let expired = bound(&e, &rt, 2, None);
    let denied = bound(&e, &rt, 3, None);
    rt.deny(RESPONDER, Scope::Session(denied)).unwrap();
    e.advance(60);
    for (id, n) in [(inactive, 1), (expired, 2), (denied, 3)] {
        assert!(rt.renew_session(APP, id, presence(&e, n)).is_err());
        assert!(rt.authorize_use(APP, id, live(&e, n)).is_err());
    }

    // Defeated: the same states, the checks removed.
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_renewal = true;
    let rt = Runtime::bootstrap(cfg).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1, 60).encode()).unwrap();
    let inactive = prepared(&e, &rt, 1, None);
    let expired = bound(&e, &rt, 2, None);
    let denied = bound(&e, &rt, 3, None);
    rt.deny(RESPONDER, Scope::Session(denied)).unwrap();
    e.advance(60);
    for (id, n) in [(inactive, 1), (expired, 2), (denied, 3)] {
        // A fresh window and a live handle for sessions that must stay dead.
        // The assertions detect what the real code prevents.
        assert!(
            rt.renew_session(APP, id, presence(&e, n)).is_ok(),
            "defeated renewal must resurrect session {n}"
        );
    }
    assert!(
        rt.authorize_use(APP, inactive, live(&e, 1)).is_ok()
            || rt.authorize_use(APP, expired, live(&e, 2)).is_ok()
    );
}

/// With the restart safeguards removed, a session an unclean restart must
/// kill renews and is used again.
#[test]
fn defeat_run_without_restart_safeguards_an_active_lease_is_restored() {
    let make = |e: &Env| {
        let rt = e.fresh();
        let id = bound(e, &rt, 1, None);
        drop(rt);
        id
    };
    let e = env();
    let id = make(&e);
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    rt.confirm_reconcile(RESPONDER).unwrap();
    e.advance(20);
    assert!(rt.renew_session(APP, id, presence(&e, 1)).is_err());
    assert!(rt.authorize_use(APP, id, live(&e, 1)).is_err());

    let e = env();
    let id = make(&e);
    let mut cfg = e.cfg();
    cfg.defeat_recovery = true;
    let (rt, report) = Runtime::open(cfg).unwrap();
    assert_eq!(report.state, State::Normal);
    // Restored without any new binding evidence.
    assert!(
        rt.authorize_use(APP, id, live(&e, 1)).is_ok(),
        "defeated recovery must restore the lease"
    );
}
