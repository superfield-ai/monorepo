//! Renewal loop tests (`crate::watcher`), a child of the binding tests so they
//! share the fixture lifecycle source.
//!
//! Honest scope: the source is a fixture standing in for fastenv and the clock
//! is a test counter, so five simulated minutes run in well under a second.
//! Development-host evidence, advisory.

use super::*;
use crate::latch::Scope;
use crate::runtime::{LocalState, Refusal};
use crate::watcher::{Outcome, Renewer, RenewerThread};
use std::time::Duration;

/// The env with a renewer over its watcher and runtime.
struct Rig {
    e: Env,
    watcher: Arc<Watcher<Fixture>>,
    rt: Arc<Runtime>,
    renewer: Renewer<Fixture>,
}

fn rig() -> Rig {
    let e = env();
    let t = Arc::clone(&e.time);
    let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
    let watcher = Arc::clone(&e.watcher);
    let rt = Arc::clone(&e.rt);
    let renewer = Renewer::new(Arc::clone(&watcher), Arc::clone(&rt), clock);
    Rig {
        e,
        watcher,
        rt,
        renewer,
    }
}

impl Rig {
    /// A bound, reconciled, running session for workload `n`.
    fn live(&self, n: u8) -> [u8; 16] {
        self.e.add(n);
        let id = self.e.session(n);
        self.watcher.bind(&self.rt, &self.e.intent(n, id)).unwrap();
        self.e.set_state(n, IncarnationState::Running);
        self.watcher.reconcile().unwrap();
        id
    }

    /// One use of the session, as the broker's per-connection check needs.
    fn use_ok(&self, id: [u8; 16]) -> Result<(), UseFault> {
        if self.watcher.reconcile_due() {
            let _ = self.watcher.reconcile();
        }
        self.watcher.authorize_use(&self.rt, APP, id).map(|_| ())
    }

    /// Advances `secs` simulated seconds, one at a time, ticking the renewer
    /// when `renew` is set. Returns the first second a use was refused, with
    /// the fault, checking every second.
    fn run(&self, id: [u8; 16], secs: u64, renew: bool) -> Option<(u64, UseFault)> {
        for s in 1..=secs {
            self.e.advance(1);
            if renew {
                self.renewer.tick();
            }
            if let Err(f) = self.use_ok(id) {
                return Some((s, f));
            }
        }
        None
    }
}

// ---- the session outlives 60 seconds while its incarnation runs ------------

#[test]
fn a_running_incarnation_keeps_its_session_for_five_minutes() {
    let r = rig();
    let id = r.live(1);
    assert_eq!(r.run(id, 300, true), None, "access lost while running");
    let v = r.rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Active);
    assert!(v.local_expires_at > r.e.now(), "deadline moved forward");
    assert!(
        v.local_expires_at <= r.e.now() + 60,
        "never past the window"
    );
    assert_eq!(r.renewer.lapsed(&id), None);
}

#[test]
fn defeat_run_without_renewal_access_ends_at_the_session_bound() {
    let r = rig();
    let id = r.live(1);
    // The session was prepared at the start of the clock and lasts 60 s.
    let (at, f) = r
        .run(id, 300, false)
        .expect("access must end without renewal");
    assert_eq!(at, 60, "access ends exactly at the 60-second bound");
    assert_eq!(f, UseFault::Runtime(Refusal::Expired));
}

#[test]
fn renewals_come_every_twenty_seconds_and_never_sooner() {
    let r = rig();
    let id = r.live(1);
    let mut renewed_at = Vec::new();
    for _ in 0..100 {
        r.e.advance(1);
        for (sid, o) in r.renewer.tick() {
            assert_eq!(sid, id);
            match o {
                Outcome::Renewed { expires_at } => {
                    assert_eq!(expires_at, r.e.now() + 60);
                    renewed_at.push(r.e.now());
                }
                Outcome::NotDue => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    let start = renewed_at[0] - 20;
    assert_eq!(
        renewed_at,
        vec![start + 20, start + 40, start + 60, start + 80, start + 100]
    );
}

// ---- it lapses, and is never renewed again -----------------------------------

#[test]
fn a_revoked_session_lapses_and_new_uses_are_refused() {
    let r = rig();
    let id = r.live(1);
    assert_eq!(r.run(id, 90, true), None);
    r.rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    // The first use after the revoke is refused at once.
    assert_eq!(r.use_ok(id), Err(UseFault::Runtime(Refusal::Denied)));
    // The next renewal lapses it for good, and the watcher forgets it.
    let mut lapsed = None;
    for _ in 0..25 {
        r.e.advance(1);
        for (_, o) in r.renewer.tick() {
            if let Outcome::Lapsed(f) = &o {
                lapsed = Some(f.clone());
            }
            assert!(
                !matches!(o, Outcome::Renewed { .. }),
                "renewed after revoke"
            );
        }
    }
    assert_eq!(lapsed, Some(UseFault::Runtime(Refusal::Denied)));
    assert_eq!(
        r.renewer.lapsed(&id),
        Some(UseFault::Runtime(Refusal::Denied))
    );
    assert_eq!(r.use_ok(id), Err(UseFault::NotBound));
    assert!(r.renewer.tick().is_empty());
}

#[test]
fn a_denied_principal_lapses_every_session_it_holds() {
    let r = rig();
    let a = r.live(1);
    let b = r.live(2);
    r.e.advance(20);
    r.rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    let out = r.renewer.tick();
    assert_eq!(out.len(), 2);
    for (_, o) in out {
        assert_eq!(o, Outcome::Lapsed(UseFault::Runtime(Refusal::Denied)));
    }
    assert!(r.renewer.lapsed(&a).is_some() && r.renewer.lapsed(&b).is_some());
}

#[test]
fn an_ended_incarnation_lapses_its_session_and_a_later_running_report_revives_nothing() {
    let r = rig();
    let id = r.live(1);
    assert_eq!(r.run(id, 70, true), None);
    r.e.set_state(1, IncarnationState::Exited);
    // Within one reconcile interval the next renewal sees the exit.
    let mut seen = None;
    for _ in 0..25 {
        r.e.advance(1);
        for (_, o) in r.renewer.tick() {
            if let Outcome::Lapsed(f) = o {
                seen = Some(f);
            }
        }
    }
    assert_eq!(seen, Some(UseFault::Gone));
    // A later report of the same incarnation running renews nothing.
    r.e.set_state(1, IncarnationState::Running);
    let deadline = r.rt.session_view(APP, id).unwrap().local_expires_at;
    for _ in 0..90 {
        r.e.advance(1);
        let out = r.renewer.tick();
        assert!(out.is_empty(), "a lapsed session was ticked: {out:?}");
    }
    assert!(r.e.now() > deadline);
    assert_eq!(
        r.rt.session_view(APP, id).unwrap().local,
        LocalState::Expired
    );
    assert_eq!(r.use_ok(id), Err(UseFault::NotBound));
}

#[test]
fn defeat_run_keeping_a_lapsed_session_renews_it_after_its_incarnation_ended() {
    let mut r = rig();
    r.renewer.defeat.keep_lapsed = true;
    let id = r.live(1);
    assert_eq!(r.run(id, 70, true), None);
    r.e.set_state(1, IncarnationState::Exited);
    for _ in 0..25 {
        r.e.advance(1);
        r.renewer.tick();
    }
    r.e.set_state(1, IncarnationState::Running);
    let mut renewed = false;
    for _ in 0..25 {
        r.e.advance(1);
        for (_, o) in r.renewer.tick() {
            renewed |= matches!(o, Outcome::Renewed { .. });
        }
    }
    assert!(
        renewed,
        "without the lapse rule an ended incarnation is renewed"
    );
}

#[test]
fn a_new_policy_epoch_lapses_the_session() {
    let r = rig();
    let id = r.live(1);
    r.e.advance(20);
    let mut p = std_policy();
    p.policy_epoch = 2;
    r.rt.apply_policy(ADMIN, &p.encode()).unwrap();
    let out = r.renewer.tick();
    assert_eq!(
        out,
        vec![(id, Outcome::Lapsed(UseFault::Runtime(Refusal::StaleEpoch)))]
    );
    // Applying a later policy never brings it back.
    for _ in 0..30 {
        r.e.advance(1);
        assert!(r.renewer.tick().is_empty());
    }
}

#[test]
fn a_stale_source_renews_nothing_and_the_session_expires_at_its_bound() {
    let r = rig();
    let id = r.live(1);
    r.e.fx.inner.lock().unwrap().down = true;
    let mut last = None;
    for _ in 0..70 {
        r.e.advance(1);
        for (_, o) in r.renewer.tick() {
            assert!(
                !matches!(o, Outcome::Renewed { .. }),
                "renewed on no liveness"
            );
            last = Some(o);
        }
    }
    // Retried while the deadline allowed, then lapsed on expiry.
    assert_eq!(
        r.renewer.lapsed(&id),
        Some(UseFault::Runtime(Refusal::Expired))
    );
    assert!(last.is_none() || matches!(last, Some(Outcome::Lapsed(_))));
    assert_eq!(
        r.rt.session_view(APP, id).unwrap().local,
        LocalState::Expired
    );
}

#[test]
fn a_recovered_source_resumes_renewal_before_the_bound() {
    let r = rig();
    let id = r.live(1);
    r.e.advance(15);
    r.e.fx.inner.lock().unwrap().down = true;
    for _ in 0..20 {
        r.e.advance(1);
        r.renewer.tick();
    }
    r.e.fx.inner.lock().unwrap().down = false;
    assert_eq!(r.run(id, 120, true), None);
}

#[test]
fn the_renewer_thread_ticks_and_stops() {
    let r = rig();
    let id = r.live(1);
    r.e.advance(20);
    let renewer = Arc::new(r.renewer);
    let th = RenewerThread::spawn(Arc::clone(&renewer), Duration::from_millis(10)).unwrap();
    let start = std::time::Instant::now();
    loop {
        let v = r.rt.session_view(APP, id).unwrap();
        if v.renewed_at == r.e.time.load(Ordering::SeqCst) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the thread never renewed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    th.stop();
}

/// ADR 0010: a journal fault clears when the journal writes again, so a
/// renewal it refused is retried and the session does not lapse.
#[test]
fn a_journal_fault_is_a_transient_renewal_refusal() {
    assert!(crate::watcher::transient(&UseFault::Runtime(
        Refusal::JournalFault
    )));
}
