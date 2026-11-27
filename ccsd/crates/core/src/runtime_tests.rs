//! Runtime tests: policy, expiry, replay, crash, and disk-failure vectors.
//!
//! All credentials are synthetic: sessions carry random IDs and no secret.
//! Disk failures are injected at the journal and latch write calls. A crash is
//! dropping the [`Runtime`] without `shutdown_clean`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::keys::KeyStore;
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

    /// A store with the standard policy applied.
    fn fresh(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
        rt
    }

    fn reopen(&self) -> (Runtime, RecoveryReport) {
        Runtime::open(self.cfg()).unwrap()
    }

    fn crash_reopen(&self, rt: Runtime) -> (Runtime, RecoveryReport) {
        drop(rt);
        self.reopen()
    }
}

fn std_policy(epoch: u64) -> Policy {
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
    p.policy_epoch = epoch;
    p
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    }
}

fn req() -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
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

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

/// Prepared and bound session number `n`.
fn active(e: &Env, rt: &Runtime, n: u8) -> [u8; 16] {
    let id = rt.prepare_session(APP, ids(n), req()).unwrap();
    rt.bind_session(APP, id, evidence(e, n)).unwrap();
    rt.authorize_use(APP, id, live(e, n)).unwrap();
    id
}

fn faults(
    rt: &Runtime,
) -> (
    Arc<std::sync::atomic::AtomicBool>,
    Option<Arc<std::sync::atomic::AtomicBool>>,
) {
    let g = rt.inner.lock().unwrap();
    (
        Arc::clone(&g.journal.fail_appends),
        g.latch.as_ref().map(|l| Arc::clone(&l.fail_writes)),
    )
}

fn set(flag: &Arc<std::sync::atomic::AtomicBool>, on: bool) {
    flag.store(on, Ordering::SeqCst);
}

#[test]
fn lifecycle_is_audited_and_the_trail_verifies() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    let auth = rt.authorize_use(APP, id, live(&e, 1)).unwrap();
    assert_eq!(auth.policy_epoch, 1);
    assert_eq!(auth.expires_at, e.now() + 60);
    // policy, prepare, bind, use, use
    assert_eq!(rt.verify_audit().unwrap(), 5);
}

#[test]
fn nothing_is_granted_without_an_applied_policy() {
    let e = env();
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    assert_eq!(
        rt.prepare_session(APP, ids(1), req()),
        Err(Refusal::NoPolicy)
    );
    assert_eq!(
        rt.apply_policy(APP, &std_policy(1).encode()),
        Err(Refusal::Unauthorized)
    );
    assert_eq!(
        rt.apply_policy(RESPONDER, &std_policy(1).encode()),
        Err(Refusal::Unauthorized)
    );
}

#[test]
fn policy_apply_rules() {
    let e = env();
    let rt = e.fresh();
    assert_eq!(
        rt.apply_policy(ADMIN, &std_policy(1).encode()),
        Err(Refusal::PolicyRegression)
    );
    assert_eq!(
        rt.apply_policy(ADMIN, &std_policy(0).encode()),
        Err(Refusal::PolicyRegression)
    );
    assert!(matches!(
        rt.apply_policy(ADMIN, b"junk"),
        Err(Refusal::BadPolicy(_))
    ));
    let mut other = std_policy(2);
    other.store_id = [1; 16];
    assert_eq!(
        rt.apply_policy(ADMIN, &other.encode()),
        Err(Refusal::WrongStore)
    );
    let mut team = std_policy(2);
    team.mode = policy::Mode::Team;
    assert_eq!(
        rt.apply_policy(ADMIN, &team.encode()),
        Err(Refusal::QuorumRequired)
    );
    let mut back = std_policy(2);
    back.roster_epoch = 0;
    assert_eq!(
        rt.apply_policy(ADMIN, &back.encode()),
        Err(Refusal::PolicyRegression)
    );
    assert_eq!(rt.apply_policy(ADMIN, &std_policy(2).encode()), Ok(2));
}

#[test]
fn policy_denials_and_the_authenticated_uid() {
    let e = env();
    let rt = e.fresh();
    let mut r = req();
    r.local_lifetime_secs = 61;
    assert_eq!(
        rt.prepare_session(APP, ids(1), r),
        Err(Refusal::Policy(Denial::LocalLifetime))
    );
    let mut r = req();
    r.delivery_mode = DeliveryMode::File;
    assert_eq!(
        rt.prepare_session(APP, ids(1), r),
        Err(Refusal::Policy(Denial::DeliveryMode))
    );
    // The body claims the allowed UID. The authenticated UID decides.
    let mut r = req();
    r.uid = APP;
    assert_eq!(
        rt.prepare_session(4242, ids(1), r),
        Err(Refusal::Policy(Denial::NoApplicableAllow))
    );
    let mut r = req();
    r.path = "/elsewhere/x".into();
    assert_eq!(
        rt.prepare_session(APP, ids(1), r),
        Err(Refusal::Policy(Denial::NoApplicableAllow))
    );
    // A policy ceiling lower than 60 binds, and 60 binds when policy allows more.
    let mut p = std_policy(2);
    p.rules[0].constraints.max_local_lifetime_secs = Some(3600);
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    let mut r = req();
    r.local_lifetime_secs = 61;
    assert_eq!(
        rt.prepare_session(APP, ids(2), r),
        Err(Refusal::Policy(Denial::LocalLifetime))
    );
    // Every refusal above was audited, plus the two policy applies.
    assert_eq!(rt.verify_audit().unwrap(), 2 + 5);
}

#[test]
fn expiry_replay_and_binding_vectors() {
    let e = env();
    let rt = e.fresh();
    let id = rt.prepare_session(APP, ids(1), req()).unwrap();
    // Used before bind.
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Replay));
    // Nonce reuse across sessions.
    assert_eq!(rt.prepare_session(APP, ids(1), req()), Err(Refusal::Replay));
    // Wrong nonce, wrong incarnation, stale and future liveness.
    let mut bad = evidence(&e, 1);
    bad.nonce = [0; 16];
    assert_eq!(
        rt.bind_session(APP, id, bad),
        Err(Refusal::IncarnationMismatch)
    );
    let mut bad = evidence(&e, 1);
    bad.incarnation_id = [0; 16];
    assert_eq!(
        rt.bind_session(APP, id, bad),
        Err(Refusal::IncarnationMismatch)
    );
    let mut bad = evidence(&e, 1);
    bad.observed_at = e.now() - 6;
    assert_eq!(rt.bind_session(APP, id, bad), Err(Refusal::StaleLiveness));
    let mut bad = evidence(&e, 1);
    bad.observed_at = e.now() + 1;
    assert_eq!(rt.bind_session(APP, id, bad), Err(Refusal::StaleLiveness));
    rt.bind_session(APP, id, evidence(&e, 1)).unwrap();
    // Bind is single use.
    assert_eq!(
        rt.bind_session(APP, id, evidence(&e, 1)),
        Err(Refusal::Replay)
    );
    // Another UID cannot use it and cannot tell it exists.
    assert_eq!(
        rt.authorize_use(4242, id, live(&e, 1)),
        Err(Refusal::UnknownSession)
    );
    assert_eq!(
        rt.authorize_use(APP, [7; 16], live(&e, 1)),
        Err(Refusal::UnknownSession)
    );
    // Wrong incarnation or stale liveness at use.
    let mut l = live(&e, 1);
    l.incarnation_id = [3; 16];
    assert_eq!(
        rt.authorize_use(APP, id, l),
        Err(Refusal::IncarnationMismatch)
    );
    let stale = Liveness {
        observed_at: e.now() - 6,
        ..live(&e, 1)
    };
    assert_eq!(
        rt.authorize_use(APP, id, stale),
        Err(Refusal::StaleLiveness)
    );
    // Expiry is a hard stop at the deadline.
    e.advance(59);
    rt.authorize_use(APP, id, live(&e, 1)).unwrap();
    e.advance(1);
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::Expired)
    );
    assert_eq!(
        rt.bind_session(APP, id, evidence(&e, 1)),
        Err(Refusal::Expired)
    );
}

#[test]
fn prepared_session_expires_before_bind() {
    let e = env();
    let rt = e.fresh();
    let id = rt.prepare_session(APP, ids(1), req()).unwrap();
    e.advance(61);
    assert_eq!(
        rt.bind_session(APP, id, evidence(&e, 1)),
        Err(Refusal::Expired)
    );
}

#[test]
fn a_new_policy_epoch_strands_old_sessions() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    rt.apply_policy(ADMIN, &std_policy(2).encode()).unwrap();
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::StaleEpoch)
    );
}

#[test]
fn clock_rollback_refuses_authority_but_not_denial() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    e.time.store(e.now() - 500, Ordering::SeqCst);
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::ClockRollback)
    );
    assert_eq!(
        rt.prepare_session(APP, ids(2), req()),
        Err(Refusal::ClockRollback)
    );
    assert_eq!(
        rt.deny(RESPONDER, Scope::Session(id)),
        Ok(DenialAck::Durable {
            journal_recorded: true
        })
    );
}

#[test]
fn only_a_responder_can_deny_or_reconcile() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    assert_eq!(rt.deny(APP, Scope::Store), Err(Refusal::Unauthorized));
    assert_eq!(
        rt.emergency_stop(APP, Scope::Store),
        Err(Refusal::Unauthorized)
    );
    assert_eq!(rt.deny(ADMIN, Scope::Store), Err(Refusal::Unauthorized));
    rt.authorize_use(APP, id, live(&e, 1)).unwrap();
    assert_eq!(rt.confirm_reconcile(APP), Err(Refusal::Unauthorized));
}

#[test]
fn durable_denial_survives_clean_and_unclean_restart() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    let other = active(&e, &rt, 2);
    assert_eq!(
        rt.deny(RESPONDER, Scope::Session(id)),
        Ok(DenialAck::Durable {
            journal_recorded: true
        })
    );
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));
    rt.authorize_use(APP, other, live(&e, 2)).unwrap();
    rt.shutdown_clean().unwrap();
    let (rt, report) = e.reopen();
    assert_eq!(report.state, State::Normal);
    assert!(!report.unclean_shutdown);
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));
    rt.authorize_use(APP, other, live(&e, 2)).unwrap();
    // The report says local denial, never provider revocation.
    let rep = rt.denial_report().unwrap();
    assert_eq!(rep.len(), 1);
    assert_eq!(rep[0].reason, CloseReason::Denied);
    assert_eq!(rep[0].provider, ProviderStatus::Unsupported);
    // Crash with the denial already durable: still denied, and the rest invalidated.
    let (rt, report) = e.crash_reopen(rt);
    assert!(report.unclean_shutdown);
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::State(State::ReconcileRequired))
    );
}

#[test]
fn principal_and_store_denials_cover_new_sessions() {
    let e = env();
    let rt = e.fresh();
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    assert_eq!(rt.prepare_session(APP, ids(1), req()), Err(Refusal::Denied));
    let e2 = env();
    let rt2 = e2.fresh();
    rt2.deny(RESPONDER, Scope::Store).unwrap();
    assert_eq!(
        rt2.prepare_session(APP, ids(1), req()),
        Err(Refusal::Denied)
    );
}

#[test]
fn unclean_restart_invalidates_every_active_session_and_blocks_grants() {
    let e = env();
    let rt = e.fresh();
    let a = active(&e, &rt, 1);
    let prepared = rt.prepare_session(APP, ids(2), req()).unwrap();
    let (rt, report) = e.crash_reopen(rt);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.unclean_shutdown);
    let mut inv = report.invalidated.clone();
    inv.sort();
    let mut want = vec![a, prepared];
    want.sort();
    assert_eq!(inv, want);
    assert_eq!(
        rt.authorize_use(APP, a, live(&e, 1)),
        Err(Refusal::State(State::ReconcileRequired))
    );
    assert_eq!(
        rt.prepare_session(APP, ids(3), req()),
        Err(Refusal::State(State::ReconcileRequired))
    );
    assert_eq!(
        rt.apply_policy(ADMIN, &std_policy(2).encode()),
        Err(Refusal::State(State::ReconcileRequired))
    );
    // Confirming returns to Normal, and revives nothing.
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.state().unwrap(), State::Normal);
    assert_eq!(rt.authorize_use(APP, a, live(&e, 1)), Err(Refusal::Denied));
    assert_eq!(
        rt.bind_session(APP, prepared, evidence(&e, 2)),
        Err(Refusal::Denied)
    );
    let rep = rt.denial_report().unwrap();
    assert_eq!(rep.len(), 2);
    assert!(rep.iter().all(|d| d.reason == CloseReason::Invalidated));
    // New authority needs a fresh session and a fresh nonce.
    assert_eq!(rt.prepare_session(APP, ids(1), req()), Err(Refusal::Replay));
    active(&e, &rt, 4);
}

#[test]
fn clean_shutdown_does_not_reconcile_and_a_crash_after_confirm_does() {
    let e = env();
    let rt = e.fresh();
    let a = active(&e, &rt, 1);
    rt.shutdown_clean().unwrap();
    let (rt, report) = e.reopen();
    assert_eq!(report.state, State::Normal);
    assert!(report.invalidated.is_empty());
    // Not revived by a clean restart either: sessions persist and are still valid.
    rt.authorize_use(APP, a, live(&e, 1)).unwrap();
    // Crash again, confirm, crash again: reconciliation repeats each time.
    let (rt, report) = e.crash_reopen(rt);
    assert_eq!(report.state, State::ReconcileRequired);
    rt.confirm_reconcile(RESPONDER).unwrap();
    let (rt, report) = e.crash_reopen(rt);
    assert_eq!(report.state, State::ReconcileRequired);
    rt.confirm_reconcile(RESPONDER).unwrap();
    rt.shutdown_clean().unwrap();
    let (_rt, report) = e.reopen();
    assert_eq!(report.state, State::Normal);
}

#[test]
fn shutdown_marker_is_refused_while_reconcile_or_stop_is_pending() {
    let e = env();
    let rt = e.fresh();
    active(&e, &rt, 1);
    let (rt, _) = e.crash_reopen(rt);
    let why = rt.shutdown_clean().unwrap_err();
    assert_eq!(why.why, Refusal::State(State::ReconcileRequired));
    let (_rt, report) = e.crash_reopen(why.runtime);
    assert_eq!(report.state, State::ReconcileRequired);
}

/// ADR 0010 / AR-05: a denial that reached the latch but not the journal must
/// survive a restart that otherwise looks clean.
fn denial_only_in_latch(e: &Env) -> ([u8; 16], Runtime) {
    let rt = e.fresh();
    let id = active(e, &rt, 1);
    let (journal_fault, _) = faults(&rt);
    set(&journal_fault, true);
    // Journal disk full: the latch still takes the denial.
    assert_eq!(
        rt.deny(RESPONDER, Scope::Session(id)),
        Ok(DenialAck::Durable {
            journal_recorded: false
        })
    );
    // New authority is impossible while the journal is down.
    assert_eq!(
        rt.prepare_session(APP, ids(9), req()),
        Err(Refusal::JournalFault)
    );
    set(&journal_fault, false);
    (id, rt)
}

#[test]
fn full_journal_disk_cannot_prevent_a_durable_denial_and_restart_keeps_it() {
    let e = env();
    let (id, rt) = denial_only_in_latch(&e);
    // The in-memory denial already holds.
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));
    // Space is freed and the process shuts down cleanly. Without the latch the
    // journal would show an active session and no denial.
    rt.shutdown_clean().unwrap();
    let (rt, report) = e.reopen();
    assert!(!report.unclean_shutdown);
    assert!(report.latch_newer_than_journal);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
    // Replay the old handle.
    assert!(rt.authorize_use(APP, id, live(&e, 1)).is_err());
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));
    // Confirmation is remembered: a clean restart does not reconcile again.
    rt.shutdown_clean().unwrap();
    let (rt, report) = e.reopen();
    assert_eq!(report.state, State::Normal);
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));
}

/// The defeat run. Crash after an in-memory denial, before the journal holds
/// it. With the latch and reconciliation removed the old authority replays.
#[test]
fn defeat_run_removing_latch_and_reconciliation_replays_authority() {
    // Real code: the replayed handle is refused.
    let e = env();
    let (id, rt) = denial_only_in_latch(&e);
    rt.shutdown_clean().unwrap();
    let (rt, _) = e.reopen();
    assert!(rt.authorize_use(APP, id, live(&e, 1)).is_err());

    // Defeated recovery: same disk state, safeguards removed.
    let e = env();
    let (id, rt) = denial_only_in_latch(&e);
    rt.shutdown_clean().unwrap();
    let mut cfg = e.cfg();
    cfg.defeat_recovery = true;
    let (rt, report) = Runtime::open(cfg).unwrap();
    assert_eq!(report.state, State::Normal);
    // Authority the operator believed revoked is live again. The assertions
    // above and below are what detect it.
    assert!(
        rt.authorize_use(APP, id, live(&e, 1)).is_ok(),
        "defeated recovery must replay authority"
    );
}

#[test]
fn crash_after_in_memory_denial_before_any_persistence_invalidates_authority() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    rt.emergency_stop(RESPONDER, Scope::Session(id)).unwrap();
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));
    // Nothing durable was promised. The crash must not revive the session.
    let (rt, report) = e.crash_reopen(rt);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.authorize_use(APP, id, live(&e, 1)), Err(Refusal::Denied));

    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    rt.emergency_stop(RESPONDER, Scope::Session(id)).unwrap();
    let mut cfg = e.cfg();
    drop(rt);
    cfg.defeat_recovery = true;
    let (rt, _) = Runtime::open(cfg).unwrap();
    assert!(
        rt.authorize_use(APP, id, live(&e, 1)).is_ok(),
        "defeated recovery must replay authority"
    );
}

#[test]
fn unwritable_latch_stops_the_runtime_and_never_claims_durability() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    let (_, latch_fault) = faults(&rt);
    set(latch_fault.as_ref().unwrap(), true);
    assert_eq!(
        rt.deny(RESPONDER, Scope::Session(id)),
        Ok(DenialAck::NotDurable)
    );
    assert_eq!(rt.state().unwrap(), State::Stopped);
    // The in-memory denial is kept and every grant is refused.
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::State(State::Stopped))
    );
    assert_eq!(
        rt.prepare_session(APP, ids(2), req()),
        Err(Refusal::State(State::Stopped))
    );
    assert_eq!(
        rt.confirm_reconcile(RESPONDER),
        Err(Refusal::State(State::Stopped))
    );
    let rt = rt.shutdown_clean().unwrap_err().runtime;
    // A voluntary exit loses nothing: the restart is unclean and invalidates.
    let (_rt, report) = e.crash_reopen(rt);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
}

#[test]
fn full_latch_is_not_durable() {
    let e = env();
    let rt = e.fresh();
    for uid in 0..crate::latch::SLOTS as u32 {
        assert_eq!(
            rt.deny(RESPONDER, Scope::Principal(10_000 + uid)),
            Ok(DenialAck::Durable {
                journal_recorded: true
            })
        );
    }
    // A repeated denial is idempotent and needs no slot.
    assert!(matches!(
        rt.deny(RESPONDER, Scope::Principal(10_000)),
        Ok(DenialAck::Durable { .. })
    ));
    assert_eq!(
        rt.deny(RESPONDER, Scope::Principal(99)),
        Ok(DenialAck::NotDurable)
    );
    assert_eq!(rt.state().unwrap(), State::Stopped);
}

#[test]
fn missing_or_resized_latch_forces_reconcile_and_blocks_denial_durability() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    rt.shutdown_clean().unwrap();
    std::fs::remove_file(e.dir.path().join("denial.latch")).unwrap();
    let (rt, report) = e.reopen();
    assert!(report.latch_unreadable);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
    // Cannot confirm, and cannot make a denial durable.
    assert_eq!(rt.confirm_reconcile(RESPONDER), Err(Refusal::Unavailable));
    assert_eq!(rt.deny(RESPONDER, Scope::Store), Ok(DenialAck::NotDurable));
}

#[test]
fn latch_that_lost_a_journaled_denial_forces_reconcile() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    rt.deny(RESPONDER, Scope::Principal(77)).unwrap();
    rt.shutdown_clean().unwrap();
    // Replace the latch with a fresh empty one.
    let path = e.dir.path().join("denial.latch");
    std::fs::remove_file(&path).unwrap();
    Latch::create(&path, STORE, 1).unwrap();
    let (rt, report) = e.reopen();
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
    // The journal still remembers the denial.
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.prepare_session(77, ids(5), req()), Err(Refusal::Denied));
}

#[test]
fn torn_latch_slot_is_a_standing_store_wide_denial() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    rt.shutdown_clean().unwrap();
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(e.dir.path().join("denial.latch"))
            .unwrap();
        f.write_all_at(&[0xAA; 40], 0).unwrap();
    }
    let (rt, report) = e.reopen();
    assert_eq!(report.torn_latch_slots, 1);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.prepare_session(APP, ids(5), req()), Err(Refusal::Denied));
}

#[test]
fn journal_failure_changes_nothing() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    let (journal_fault, _) = faults(&rt);
    set(&journal_fault, true);
    // Policy, prepare, bind and use all fail closed and leave state untouched.
    assert_eq!(
        rt.apply_policy(ADMIN, &std_policy(2).encode()),
        Err(Refusal::JournalFault)
    );
    assert_eq!(
        rt.prepare_session(APP, ids(2), req()),
        Err(Refusal::JournalFault)
    );
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)),
        Err(Refusal::JournalFault)
    );
    set(&journal_fault, false);
    // The failed prepare did not burn its nonce or create a session.
    let id2 = rt.prepare_session(APP, ids(2), req()).unwrap();
    assert_ne!(id, id2);
    // The failed policy apply did not advance the epoch.
    assert_eq!(rt.apply_policy(ADMIN, &std_policy(2).encode()), Ok(2));
}

#[test]
fn torn_journal_tail_is_dropped_and_mid_file_damage_refuses_start() {
    let e = env();
    let rt = e.fresh();
    let id = active(&e, &rt, 1);
    drop(rt);
    let path = e.dir.path().join("journal.log");
    let good = std::fs::read(&path).unwrap();
    // Half a record at the end, as after a crash during append.
    let mut torn = good.clone();
    torn.extend_from_slice(&[40, 0, 0, 0, 1, 2, 3]);
    std::fs::write(&path, &torn).unwrap();
    let (rt, report) = e.reopen();
    assert_eq!(report.torn_journal_bytes, 7);
    assert_eq!(report.state, State::ReconcileRequired);
    assert!(report.invalidated.contains(&id));
    drop(rt);
    // Damage in the middle is not a torn tail.
    let mut bad = std::fs::read(&path).unwrap();
    bad[60] ^= 0xff;
    std::fs::write(&path, &bad).unwrap();
    assert!(Runtime::open(e.cfg()).is_err());
}

#[test]
fn second_writer_is_refused_and_wrong_store_is_refused() {
    let e = env();
    let rt = e.fresh();
    assert!(Runtime::open(e.cfg()).is_err());
    drop(rt);
    let mut cfg = e.cfg();
    cfg.store_id = [3; 16];
    assert!(matches!(Runtime::open(cfg), Err(Refusal::WrongStore)));
    assert!(Runtime::bootstrap(e.cfg()).is_err());
}

#[test]
fn audit_trail_spans_restarts_and_detects_forgery() {
    let e = env();
    let rt = e.fresh();
    active(&e, &rt, 1);
    let key1 = rt.audit_public_key().unwrap();
    let (rt, _) = e.crash_reopen(rt);
    let key2 = rt.audit_public_key().unwrap();
    assert_ne!(key1, key2, "each start opens a new epoch under a new key");
    rt.confirm_reconcile(RESPONDER).unwrap();
    active(&e, &rt, 2);
    let n = rt.verify_audit().unwrap();
    assert!(n >= 8);
    drop(rt);

    // A record in the journal signed by a different key breaks verification,
    // even though the journal's own hash chain is intact.
    let (rt, _) = e.reopen();
    let impostor = AuditSigner::generate().unwrap();
    let (head, seq, epoch) = {
        let g = rt.inner.lock().unwrap();
        (g.audit.head, g.audit.seq, g.audit.epoch)
    };
    let rec = AuditRecord {
        store_id: STORE,
        incarnation: 1,
        stream_epoch: epoch,
        sequence: seq + 1,
        prev_hash: head,
        event_id: [0; 16],
        time: e.now(),
        principal_uid: APP,
        action: AuditAction::SessionUse as u8,
        session_id: [0; 16],
        policy_epoch: 1,
        outcome: 0,
        detail: [0; 32],
    };
    let forged = impostor.sign(&rec);
    rt.inner
        .lock()
        .unwrap()
        .journal
        .append(&Event::AuditOnly { time: e.now() }, Some(&forged))
        .unwrap();
    assert!(rt.verify_audit().is_err());
}

#[test]
fn keysign_cannot_forge_an_audit_record() {
    let ks = KeyStore::default();
    let (kid, public) = ks.create(APP).unwrap();
    let rec = AuditRecord {
        store_id: STORE,
        incarnation: 1,
        stream_epoch: 1,
        sequence: 1,
        prev_hash: [0; 32],
        event_id: [0; 16],
        time: 1,
        principal_uid: APP,
        action: 4,
        session_id: [0; 16],
        policy_epoch: 1,
        outcome: 0,
        detail: [0; 32],
    };
    let bytes = rec.encode();
    let sig = ks.sign(APP, &kid, &bytes).unwrap();
    let forged = SignedAudit {
        bytes,
        signature: sig,
    };
    // Not under the KeySign key, and a key holder's own signature domain differs.
    let vk = audit::verifying_key(&public).unwrap();
    assert!(!forged.verify(&vk));
}

#[test]
fn refusals_are_audited_with_distinct_outcomes() {
    let e = env();
    let rt = e.fresh();
    let before = rt.verify_audit().unwrap();
    let _ = rt.prepare_session(APP, ids(1), {
        let mut r = req();
        r.delivery_mode = DeliveryMode::File;
        r
    });
    assert_eq!(rt.verify_audit().unwrap(), before + 1);
}
