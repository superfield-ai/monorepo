//! Binding, receipt and reconciliation tests.
//!
//! Honest scope: a fixture [`LifecycleSource`] stands in for fastenv. There is
//! no fastenv wire client, no real workload and no real provider. The clock is
//! a test counter. Developer-host evidence, advisory.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, Policy, RuleKind};
use crate::runtime::{Config, SessionIds};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const RESPONDER: u32 = 3;
const PEER: &str = "fastenv@/run/fastenv.sock";

#[derive(Clone)]
struct Fixture {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    peer: String,
    records: BTreeMap<[u8; 16], PreparedRecord>,
    seq: u64,
    down: bool,
    snap_age: u64,
    /// Seconds the clock ticks while the source answers, before it stamps.
    tick: u64,
    /// Seconds ahead of the clock the source stamps an observation.
    ahead: u64,
    now: Arc<AtomicU64>,
}

impl Inner {
    /// The source's stamp: the clock after this answer's tick, then skewed.
    fn stamp(&self) -> u64 {
        let t = self.now.fetch_add(self.tick, Ordering::SeqCst) + self.tick;
        t.saturating_sub(self.snap_age) + self.ahead
    }
}

impl LifecycleSource for Fixture {
    fn peer(&self) -> String {
        self.inner.lock().unwrap().peer.clone()
    }
    fn attest(&self, inc: &[u8; 16]) -> Result<PreparedRecord, SourceError> {
        let g = self.inner.lock().unwrap();
        if g.down {
            return Err(SourceError::Unavailable);
        }
        let mut r = g.records.get(inc).cloned().ok_or(SourceError::NotFound)?;
        r.observed_at = g.stamp();
        Ok(r)
    }
    fn snapshot(&self) -> Result<Snapshot, SourceError> {
        let g = self.inner.lock().unwrap();
        if g.down {
            return Err(SourceError::Unavailable);
        }
        Ok(Snapshot {
            seq: g.seq,
            observed_at: g.stamp(),
            incarnations: g.records.iter().map(|(k, v)| (*k, v.state)).collect(),
        })
    }
}

struct Env {
    _dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    rt: Arc<Runtime>,
    fx: Fixture,
    watcher: Arc<Watcher<Fixture>>,
    verifier: ReceiptVerifier,
}

fn enrollment() -> Enrollment {
    Enrollment {
        domain: "dom".into(),
        audience: "fastenv-dom".into(),
        issuer_id: [7; 16],
        key_epoch: 3,
        pinned_peer: PEER.into(),
    }
}

fn std_policy() -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )]);
    p.policy_epoch = 1;
    p
}

fn record(n: u8, now: u64) -> PreparedRecord {
    let inc = [n + 100; 16];
    PreparedRecord {
        boot_id: [5; 16],
        pid: 4242,
        start_time: 77,
        cgroup: format!("/fastenv/dom/inc-{}", uuid_text(&inc)),
        domain: "dom".into(),
        deployment: "dep".into(),
        service_id: [n; 16],
        generation: 2,
        incarnation_id: inc,
        digest: [n + 7; 32],
        nonce: [n + 50; 16],
        state: IncarnationState::Prepared,
        observed_at: now,
    }
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let time = Arc::new(AtomicU64::new(1_000));
    let t = Arc::clone(&time);
    let mut c = Config::new(dir.path(), STORE);
    c.admins = BTreeSet::from([ADMIN]);
    c.responders = BTreeSet::from([RESPONDER]);
    c.clock = Arc::new(move || t.load(Ordering::SeqCst));
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    let fx = Fixture {
        inner: Arc::new(Mutex::new(Inner {
            peer: PEER.into(),
            records: BTreeMap::new(),
            seq: 10,
            down: false,
            snap_age: 0,
            tick: 0,
            ahead: 0,
            now: Arc::clone(&time),
        })),
    };
    let signer = ReceiptSigner::generate().unwrap();
    let verifier = ReceiptVerifier::new(&enrollment(), &signer.public_key()).unwrap();
    let t2 = Arc::clone(&time);
    let watcher = Watcher::new(
        fx.clone(),
        enrollment(),
        signer,
        Arc::new(move || t2.load(Ordering::SeqCst)),
        15,
    );
    Env {
        _dir: dir,
        time,
        rt: Arc::new(rt),
        fx,
        watcher: Arc::new(watcher),
        verifier,
    }
}

impl Env {
    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }
    fn advance(&self, s: u64) {
        self.time.fetch_add(s, Ordering::SeqCst);
    }
    fn add(&self, n: u8) {
        let r = record(n, self.now());
        self.fx
            .inner
            .lock()
            .unwrap()
            .records
            .insert(r.incarnation_id, r);
    }
    fn set_state(&self, n: u8, st: IncarnationState) {
        let mut g = self.fx.inner.lock().unwrap();
        g.records.get_mut(&[n + 100; 16]).unwrap().state = st;
    }
    fn session(&self, n: u8) -> [u8; 16] {
        let mut r = request();
        r.upstream_lifetime_secs = None;
        r.local_lifetime_secs = 60;
        self.rt
            .prepare_session(
                APP,
                SessionIds {
                    service_id: [n; 16],
                    incarnation_id: [n + 100; 16],
                    nonce: [n + 50; 16],
                    digest: [n + 7; 32],
                    job_deadline: None,
                },
                r,
            )
            .unwrap()
    }
    fn intent(&self, n: u8, id: [u8; 16]) -> BindingIntent {
        BindingIntent {
            uid: APP,
            session_id: id,
            domain: "dom".into(),
            deployment: "dep".into(),
            service_id: [n; 16],
            generation: 2,
            incarnation_id: [n + 100; 16],
            digest: [n + 7; 32],
            nonce: [n + 50; 16],
        }
    }
    fn expected(&self, n: u8) -> Expected {
        Expected {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            digest: [n + 7; 32],
            service_id: [n; 16],
            policy_epoch: 1,
        }
    }
    /// A bound, reconciled, running session.
    fn live(&self, n: u8) -> [u8; 16] {
        self.add(n);
        let id = self.session(n);
        self.watcher.bind(&self.rt, &self.intent(n, id)).unwrap();
        self.set_state(n, IncarnationState::Running);
        self.watcher.reconcile().unwrap();
        id
    }
}

// ---- binding a prepared workload ---------------------------------------------

#[test]
fn a_prepared_workload_binds_and_receives_one_typed_receipt() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    let r = e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    assert_eq!(r.body.audience, "fastenv-dom");
    assert_eq!(r.body.key_epoch, 3);
    assert_eq!(r.body.policy_epoch, 1);
    assert_eq!(r.body.expires_at - r.body.issued_at, 15);
    assert_eq!(r.body.incarnation_id, [101; 16]);
    e.verifier
        .verify_and_consume(&r, &e.expected(1), e.now())
        .unwrap();
    // The bind is audited by core and the chain still verifies.
    assert!(e.rt.verify_audit().unwrap() > 0);
}

#[test]
fn a_receipt_is_single_use() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    let r = e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    e.verifier
        .verify_and_consume(&r, &e.expected(1), e.now())
        .unwrap();
    assert_eq!(
        e.verifier.verify_and_consume(&r, &e.expected(1), e.now()),
        Err(ReceiptFault::Replay)
    );
}

#[test]
fn a_replayed_session_bind_is_refused() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::Runtime(Refusal::Replay))
    );
}

#[test]
fn a_receipt_replayed_onto_a_replacement_incarnation_is_refused() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    let r = e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    // The replacement has another incarnation and nonce.
    assert_eq!(
        e.verifier.verify_and_consume(&r, &e.expected(2), e.now()),
        Err(ReceiptFault::WrongIncarnation)
    );
    // And the original is unconsumed: the refusal did not burn it.
    e.verifier
        .verify_and_consume(&r, &e.expected(1), e.now())
        .unwrap();
}

#[test]
fn receipt_checks_refuse_each_forged_or_stale_field() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    let good = e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    let v = &e.verifier;
    let now = e.now();
    let mut r = good.clone();
    r.body.audience = "other".into();
    assert_eq!(
        v.verify_and_consume(&r, &e.expected(1), now),
        Err(ReceiptFault::BadSignature)
    );
    let mut r = good.clone();
    r.signature[0] ^= 1;
    assert_eq!(
        v.verify_and_consume(&r, &e.expected(1), now),
        Err(ReceiptFault::BadSignature)
    );
    let mut r = good.clone();
    r.body.issuer_id = [8; 16];
    assert_eq!(
        v.verify_and_consume(&r, &e.expected(1), now),
        Err(ReceiptFault::UnknownIssuer)
    );
    let mut want = e.expected(1);
    want.policy_epoch = 2;
    assert_eq!(
        v.verify_and_consume(&good, &want, now),
        Err(ReceiptFault::StalePolicyEpoch)
    );
    assert_eq!(
        v.verify_and_consume(&good, &e.expected(1), now + 15),
        Err(ReceiptFault::Expired)
    );
    // A verifier enrolled for another audience refuses a correctly signed receipt.
    let mut other = enrollment();
    other.audience = "elsewhere".into();
    let signer = ReceiptSigner::generate().unwrap();
    let ov = ReceiptVerifier::new(&other, &signer.public_key()).unwrap();
    assert_eq!(
        ov.verify_and_consume(&good, &e.expected(1), now),
        Err(ReceiptFault::BadSignature)
    );
}

// ---- direct verification --------------------------------------------------------

#[test]
fn a_forged_caller_intent_for_a_foreign_incarnation_is_refused() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    // The caller claims a digest the prepared record does not have.
    let mut bad = e.intent(1, id);
    bad.digest = [99; 32];
    assert_eq!(e.watcher.bind(&e.rt, &bad), Err(BindFault::Mismatch));
    // The caller names an incarnation fastenv never prepared.
    let mut ghost = e.intent(1, id);
    ghost.incarnation_id = [250; 16];
    assert_eq!(
        e.watcher.bind(&e.rt, &ghost),
        Err(BindFault::UnknownIncarnation)
    );
    // The session is still unbound: a refusal grants nothing.
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::NotBound)
    );
}

#[test]
fn a_record_from_another_domain_nonce_or_state_is_refused() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    {
        let mut g = e.fx.inner.lock().unwrap();
        g.records.get_mut(&[101; 16]).unwrap().domain = "evil".into();
    }
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::Mismatch)
    );
    e.add(1);
    e.set_state(1, IncarnationState::Running);
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::NotPrepared)
    );
    e.add(1);
    {
        let mut g = e.fx.inner.lock().unwrap();
        g.records.get_mut(&[101; 16]).unwrap().cgroup = "/fastenv/dom/inc-someone-else".into();
    }
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::IncompleteIdentity)
    );
}

#[test]
fn an_unenrolled_peer_and_an_unreachable_source_bind_nothing() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    e.fx.inner.lock().unwrap().peer = "someone@/tmp/x".into();
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::NotEnrolled)
    );
    e.fx.inner.lock().unwrap().peer = PEER.into();
    e.fx.inner.lock().unwrap().down = true;
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::SourceUnavailable)
    );
}

#[test]
fn a_stale_observation_is_refused() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    e.fx.inner.lock().unwrap().snap_age = 6;
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::StaleObservation)
    );
}

#[test]
fn an_observation_from_the_future_is_refused() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    e.fx.inner.lock().unwrap().ahead = 1;
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::StaleObservation)
    );
}

/// The clock ticks while the source answers, so the observation is stamped a
/// second after the bind began. It is fresh, so the bind is accepted, and the
/// receipt is issued at the observation's own second.
#[test]
fn a_clock_tick_during_attest_still_binds_a_fresh_observation() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    let before = e.now();
    e.fx.inner.lock().unwrap().tick = 1;
    let r = e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    assert_eq!(e.now(), before + 1);
    assert_eq!(r.body.issued_at, before + 1);
    e.verifier
        .verify_and_consume(&r, &e.expected(1), e.now())
        .unwrap();
}

/// A tick during the answer never hides an old or a future observation.
#[test]
fn a_clock_tick_during_attest_still_refuses_stale_and_future_observations() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    {
        let mut g = e.fx.inner.lock().unwrap();
        g.tick = 1;
        g.snap_age = 6;
    }
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::StaleObservation)
    );
    {
        let mut g = e.fx.inner.lock().unwrap();
        g.snap_age = 0;
        g.ahead = 1;
    }
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::StaleObservation)
    );
}

/// Reconciliation reads its clock after the snapshot answers too, so a tick
/// there keeps use and renewal's liveness: the paths share no early read.
#[test]
fn a_clock_tick_during_the_snapshot_still_reconciles_and_authorizes() {
    let e = env();
    let id = e.live(1);
    e.fx.inner.lock().unwrap().tick = 1;
    e.watcher.reconcile().unwrap();
    e.watcher.authorize_use(&e.rt, APP, id).unwrap();
}

/// The defeat run for the read order: read the bind's `now` before the source
/// answers, and the same tick refuses a fresh observation as stale.
#[test]
fn defeat_reading_now_before_attest_refuses_a_fresh_bind() {
    let mut e = env();
    Arc::get_mut(&mut e.watcher)
        .unwrap()
        .defeat
        .now_before_attest = true;
    e.add(1);
    let id = e.session(1);
    e.fx.inner.lock().unwrap().tick = 1;
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(1, id)),
        Err(BindFault::StaleObservation)
    );
}

/// The defeat run: skip direct prepared-state verification and freshness, and
/// a foreign incarnation the source never prepared gets credential authority.
/// The same inputs are refused with the safeguard on.
#[test]
fn defeat_skipping_direct_verification_lets_a_foreign_incarnation_in() {
    // Safeguard on: the foreign incarnation (nothing prepared in the source) is refused.
    let e = env();
    let id = e.session(3);
    assert_eq!(
        e.watcher.bind(&e.rt, &e.intent(3, id)),
        Err(BindFault::UnknownIncarnation)
    );
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::NotBound)
    );

    // Safeguard off (unsafe fixture): the caller's word is enough, a receipt
    // is signed and the session is bound.
    let mut e = env();
    Arc::get_mut(&mut e.watcher)
        .unwrap()
        .defeat
        .skip_direct_verification = true;
    let id = e.session(3);
    let r = e.watcher.bind(&e.rt, &e.intent(3, id)).unwrap();
    e.verifier
        .verify_and_consume(&r, &e.expected(3), e.now())
        .unwrap();
    assert_eq!(
        e.rt.session_view(APP, id).unwrap().local,
        crate::runtime::LocalState::Active
    );

    // Stale observation, same fixture: also accepted when the check is off.
    let mut e2 = env();
    Arc::get_mut(&mut e2.watcher)
        .unwrap()
        .defeat
        .skip_direct_verification = true;
    e2.add(4);
    e2.fx.inner.lock().unwrap().snap_age = 60;
    let id = e2.session(4);
    e2.watcher.bind(&e2.rt, &e2.intent(4, id)).unwrap();
}

// ---- liveness, gaps and lost exit streams -----------------------------------------

#[test]
fn use_needs_a_fresh_reconciliation() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    // Bound but never reconciled.
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::Stale)
    );
    assert!(e.watcher.reconcile_due());
    e.watcher.reconcile().unwrap();
    assert!(!e.watcher.reconcile_due());
    assert!(e.watcher.authorize_use(&e.rt, APP, id).is_ok());
    e.advance(5);
    assert!(e.watcher.reconcile_due());
    assert!(e.watcher.authorize_use(&e.rt, APP, id).is_ok());
    e.advance(1);
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::Stale)
    );
}

#[test]
fn a_lost_exit_stream_is_bounded_by_the_independent_snapshot() {
    let e = env();
    let id = e.live(1);
    assert!(e.watcher.authorize_use(&e.rt, APP, id).is_ok());
    // The workload dies. No exit event ever arrives.
    e.set_state(1, IncarnationState::Exited);
    // Until the next snapshot the old observation still stands, for at most 5 s.
    e.advance(5);
    assert!(e.watcher.authorize_use(&e.rt, APP, id).is_ok());
    e.advance(1);
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::Stale)
    );
    // The snapshot then shows the exit and use stays denied.
    e.watcher.reconcile().unwrap();
    assert_eq!(e.watcher.authorize_use(&e.rt, APP, id), Err(UseFault::Gone));
}

#[test]
fn an_exit_event_denies_at_once() {
    let e = env();
    let id = e.live(1);
    e.watcher
        .observe_event(11, [101; 16], IncarnationState::Exited);
    // seq 11 follows the snapshot's 10, so no gap, but the state is Exited.
    assert_eq!(e.watcher.authorize_use(&e.rt, APP, id), Err(UseFault::Gone));
}

#[test]
fn an_event_gap_denies_until_a_snapshot_closes_it() {
    let e = env();
    let id = e.live(1);
    // 12 arrives after 10: event 11 was lost.
    e.watcher
        .observe_event(12, [101; 16], IncarnationState::Running);
    assert_eq!(e.watcher.authorize_use(&e.rt, APP, id), Err(UseFault::Gap));
    assert!(e.watcher.reconcile_due());
    e.fx.inner.lock().unwrap().seq = 12;
    e.watcher.reconcile().unwrap();
    assert!(e.watcher.authorize_use(&e.rt, APP, id).is_ok());
}

#[test]
fn an_unreachable_source_or_a_rolled_back_snapshot_leaves_the_watcher_stale() {
    let e = env();
    let id = e.live(1);
    e.fx.inner.lock().unwrap().down = true;
    assert_eq!(e.watcher.reconcile(), Err(UseFault::Stale));
    e.advance(6);
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::Stale)
    );
    e.fx.inner.lock().unwrap().down = false;
    e.fx.inner.lock().unwrap().seq = 3;
    assert_eq!(e.watcher.reconcile(), Err(UseFault::Stale));
    e.fx.inner.lock().unwrap().seq = 10;
    e.fx.inner.lock().unwrap().snap_age = 9;
    assert_eq!(e.watcher.reconcile(), Err(UseFault::Stale));
    e.fx.inner.lock().unwrap().snap_age = 0;
    e.watcher.reconcile().unwrap();
    assert!(e.watcher.authorize_use(&e.rt, APP, id).is_ok());
}

#[test]
fn a_session_the_watcher_did_not_bind_gets_no_liveness() {
    let e = env();
    e.add(1);
    let id = e.session(1);
    e.watcher.reconcile().unwrap();
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP, id),
        Err(UseFault::NotBound)
    );
    assert_eq!(
        e.watcher.authorize_use(&e.rt, APP + 1, id),
        Err(UseFault::NotBound)
    );
}

#[test]
fn a_bound_session_renews_only_on_a_fresh_observation() {
    let e = env();
    let id = e.live(1);
    e.advance(20);
    e.watcher.reconcile().unwrap();
    let r = e.watcher.renew(&e.rt, APP, id).unwrap();
    assert!(r.expires_at > e.now());
    e.advance(25);
    assert_eq!(e.watcher.renew(&e.rt, APP, id), Err(UseFault::Stale));
}

// The renewal loop's tests share this fixture source.
#[path = "watcher_tests.rs"]
mod watcher_tests;

#[path = "fastenv_source_tests.rs"]
mod fastenv_source_tests;
