//! The lifecycle watcher's renewal loop (chapter 7, "Liveness, expiry, and
//! denial"). Feature `ccsd-broker-supervision-and-session-renewal`.
//!
//! A bound session lasts at most its policy window, 60 seconds by default
//! ([`crate::runtime::SESSION_MAX_LIFETIME_SECS`]). Chapter 7: "Long-running
//! services renew their 60-second local session before expiry, normally every
//! 20 seconds, only with fresh incarnation liveness and current policy.
//! Failure to renew closes local authority at expiry." [`Renewer`] is the
//! piece that does that renewing. On every [`Renewer::tick`] it:
//!
//! 1. reconciles the [`Watcher`] against an independent snapshot when one is
//!    due (at least every [`RECONCILE_INTERVAL_SECS`]),
//! 2. journals the expiry of every session past its deadline
//!    ([`Runtime::expire_due`]),
//! 3. renews each session the watcher bound once
//!    [`RENEW_MIN_INTERVAL_SECS`] have passed since its last extension, through
//!    [`Watcher::renew`], which needs a reconciliation at most 5 seconds old
//!    that shows the session's exact incarnation `prepared` or `running`.
//!
//! A session lapses, and is never renewed again, when its incarnation exited
//! or left the snapshot ([`UseFault::Gone`]) or when core refuses the renewal
//! for any reason other than the transient ones below: a revoke or denial
//! (`Denied`), a new policy epoch (`StaleEpoch`), expiry, an incarnation,
//! service or digest that does not match, a closed or unknown session, or a
//! store that is stopped or reconciling. The watcher then forgets the session
//! ([`Watcher::forget`]), so it also authorizes no further use, and core keeps
//! refusing it until its deadline closes it for good.
//!
//! Transient, retried on the next tick while the deadline still allows: a
//! stale or failed snapshot (`Stale`), an open event gap (`Gap`), an old
//! observation (`StaleLiveness`), a renewal core finds too early
//! (`RenewTooEarly`), a paused mandatory source (`SourcePaused`) and a journal
//! that could not be written (`Unavailable`). None of these extends anything:
//! if they last until the deadline, the session expires.
//!
//! Honest scope: the watcher's [`LifecycleSource`] is a trait. Its real
//! implementation is the fastenv wire client
//! ([`crate::fastenv_source::FastenvSource`], decided from canon, 6 November
//! 2026), and this loop is proven against a fixture source and against a real
//! in-process fastenv server (`fastenv_source_tests.rs`). The `ccsd` daemon
//! runs one [`RenewerThread`] over that client when started with `--fastenv`
//! (`crate::fastenv_watch`, feature `ccsd-daemon-renews-from-fastenv`). See
//! `ccsd/docs/architecture.md`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::binding::{LifecycleSource, UseFault, Watcher, RECONCILE_INTERVAL_SECS};
use crate::runtime::{Clock, LocalState, Refusal, Runtime, RENEW_MIN_INTERVAL_SECS};

/// What one tick did for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Extended to this deadline.
    Renewed { expires_at: u64 },
    /// Not due yet: fewer than [`RENEW_MIN_INTERVAL_SECS`] since the last
    /// extension.
    NotDue,
    /// Not renewed this tick, for a reason that may clear. Retried next tick.
    Retry(UseFault),
    /// Lapsed for good: the watcher forgot the session.
    Lapsed(UseFault),
}

/// Whether a renewal refusal may clear by itself. Every other refusal lapses
/// the session, so the list is the short one.
pub(crate) fn transient(f: &UseFault) -> bool {
    matches!(
        f,
        UseFault::Stale
            | UseFault::Gap
            | UseFault::Runtime(
                Refusal::StaleLiveness
                    | Refusal::RenewTooEarly
                    | Refusal::SourcePaused
                    | Refusal::Unavailable
                    | Refusal::JournalFault
            )
    )
}

/// Test-only switches that skip a safeguard, to show what it prevents.
#[cfg(test)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Defeat {
    /// Keep a session after a refusal that should lapse it, and retry it.
    pub keep_lapsed: bool,
}

/// Renews the sessions one [`Watcher`] bound, for as long as each one's exact
/// incarnation runs and core allows it.
pub struct Renewer<S: LifecycleSource> {
    watcher: Arc<Watcher<S>>,
    rt: Arc<Runtime>,
    clock: Clock,
    /// Sessions that lapsed, so a session is never renewed after it lapsed
    /// even if something put it back in the watcher.
    lapsed: Mutex<BTreeMap<[u8; 16], UseFault>>,
    #[cfg(test)]
    pub(crate) defeat: Defeat,
}

impl<S: LifecycleSource> Renewer<S> {
    pub fn new(watcher: Arc<Watcher<S>>, rt: Arc<Runtime>, clock: Clock) -> Self {
        Self {
            watcher,
            rt,
            clock,
            lapsed: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            defeat: Defeat::default(),
        }
    }

    /// Why a session lapsed, if it did.
    pub fn lapsed(&self, id: &[u8; 16]) -> Option<UseFault> {
        self.lapsed.lock().unwrap().get(id).cloned()
    }

    /// One pass: reconcile when due, journal expiries, renew what is due.
    /// Returns what it did for each session the watcher tracked.
    pub fn tick(&self) -> Vec<([u8; 16], Outcome)> {
        if self.watcher.reconcile_due() {
            // A failed reconciliation leaves the watcher stale, and every
            // renewal below then waits with `Stale`.
            let _ = self.watcher.reconcile();
        }
        let _ = self.rt.expire_due();
        let now = (self.clock)();
        let mut out = Vec::new();
        for (id, uid) in self.watcher.bound_sessions() {
            if self.lapsed.lock().unwrap().contains_key(&id) {
                self.watcher.forget(&id);
                continue;
            }
            // A session core already closed lapses here, even while the
            // source is stale and the watcher could not reach core's check.
            let (due, closed) = match self.rt.session_view(uid, id) {
                Ok(v) => (
                    now >= v.renewed_at.saturating_add(RENEW_MIN_INTERVAL_SECS),
                    match v.local {
                        LocalState::Expired => Some(Refusal::Expired),
                        LocalState::Denied | LocalState::Invalidated => Some(Refusal::Denied),
                        LocalState::Inactive | LocalState::Active => None,
                    },
                ),
                // Unknown to core: renew below and let core's refusal lapse it.
                Err(_) => (true, None),
            };
            let outcome = if let Some(r) = closed {
                self.lapse(id, UseFault::Runtime(r))
            } else if !due {
                Outcome::NotDue
            } else {
                match self.watcher.renew(&self.rt, uid, id) {
                    Ok(r) => Outcome::Renewed {
                        expires_at: r.expires_at,
                    },
                    Err(f) if transient(&f) => Outcome::Retry(f),
                    Err(f) => self.lapse(id, f),
                }
            };
            out.push((id, outcome));
        }
        out
    }

    fn lapse(&self, id: [u8; 16], f: UseFault) -> Outcome {
        #[cfg(test)]
        if self.defeat.keep_lapsed {
            return Outcome::Retry(f);
        }
        self.lapsed.lock().unwrap().insert(id, f.clone());
        self.watcher.forget(&id);
        Outcome::Lapsed(f)
    }
}

/// [`RECONCILE_INTERVAL_SECS`] as a tick period bound: ticking at least this
/// often keeps the watcher's observation fresh.
pub const MAX_TICK: Duration = Duration::from_secs(RECONCILE_INTERVAL_SECS);

/// A renewer running on its own thread. Dropping it, or [`Self::stop`], ends
/// the thread within one period.
pub struct RenewerThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RenewerThread {
    /// Ticks `renewer` every `period`, capped at [`MAX_TICK`].
    pub fn spawn<S>(renewer: Arc<Renewer<S>>, period: Duration) -> std::io::Result<Self>
    where
        S: LifecycleSource + Send + Sync + 'static,
    {
        let period = period.min(MAX_TICK).max(Duration::from_millis(10));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("ccsd-renewer".into())
            .spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    renewer.tick();
                    std::thread::park_timeout(period);
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl Drop for RenewerThread {
    fn drop(&mut self) {
        self.halt();
    }
}

// Tests: `watcher_tests.rs`, a child of the binding tests so it shares their
// fixture lifecycle source.
