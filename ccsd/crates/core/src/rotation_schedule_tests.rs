//! Scheduled rotation tests (ADR 0007), against a LOCAL FIXTURE PROVIDER and a
//! test clock.
//!
//! Honest scope: no real provider, network or credential. The clock is an
//! atomic the test moves. A crash is a dropped `Runtime` over the same journal
//! and a reopen. The broker is a helper that polls `rotation_orders` and runs
//! the fixture adapter, as `ccsd-pg-broker` would. Nothing here shows the
//! daemon calling the tick, a real provider, or a real timer.

use super::super::schedule_step::coverage_gate;
use super::super::{RotationSchedule, ScheduleAction as A, ScheduleFault};
use super::*;
use std::time::Duration;

const ANCHOR: u64 = 2_000;
const INTERVAL: u64 = 3_600;
const WINDOW: u64 = 600;
const OVERLAP: u64 = 300;

fn sched(path: &str, retries: u8) -> RotationSchedule {
    RotationSchedule {
        id: "nightly".into(),
        path: path.into(),
        actor_uid: ADMIN,
        anchor: ANCHOR,
        interval_secs: INTERVAL,
        window_secs: WINDOW,
        max_retries: retries,
        job_deadline_secs: 3_000,
        overlap_secs: OVERLAP,
    }
}

fn cfg_with(e: &Env, s: Vec<RotationSchedule>) -> Config {
    let mut c = e.cfg();
    c.rotation_adapters = [
        ("prov-a".to_string(), "fixture-rotation".to_string()),
        ("prov-bare".to_string(), "fixture-no-canary".to_string()),
    ]
    .into_iter()
    .collect();
    c.rotation_schedules = s;
    c
}

fn stocked_with(c: Config, e: &Env) -> Runtime {
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &std_policy(e).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    let v = || Zeroizing::new(ROOT.to_vec());
    rt.import_secret(ADMIN, APP, KEY, 1, "prov-a", v()).unwrap();
    rt.import_secret(ADMIN, APP, "/app/bare", 1, "prov-bare", v())
        .unwrap();
    rt.import_secret(ADMIN, APP, "/app/noadapter", 1, "prov-b", v())
        .unwrap();
    rt
}

fn reopen_with(c: Config) -> Runtime {
    let (rt, rep) = Runtime::open(c).unwrap();
    assert!(rep.unclean_shutdown);
    rt.confirm_reconcile(RESPONDER).unwrap();
    rt
}

fn at(e: &Env, t: u64) {
    e.time.store(t, Ordering::SeqCst);
}

/// The broker of `prov-a`: carries out every journaled order against `a`.
fn broker(rt: &Runtime, a: &Fake) {
    for _ in 0..4 {
        let orders = rt.rotation_orders(BROKER_A).unwrap();
        if orders.is_empty() {
            return;
        }
        for o in orders {
            let job = o.call.job_id;
            match (o.step, o.call.target) {
                (RotationStep::Stage, _) => match a.stage_rotation(&o.call) {
                    StageOutcome::Staged { candidate, secret } => {
                        rt.rotation_report_candidate(BROKER_A, job, candidate, secret)
                            .unwrap();
                    }
                    StageOutcome::Failed => {
                        rt.rotation_report(BROKER_A, job, RotationReport::Failed)
                            .unwrap();
                    }
                    _ => panic!("fixture stage outcome"),
                },
                (RotationStep::Canary, _) => {
                    let r = match a.canary(&o.call) {
                        CanaryOutcome::Passed => RotationReport::CanaryPassed,
                        _ => RotationReport::CanaryFailed,
                    };
                    rt.rotation_report(BROKER_A, job, r).unwrap();
                }
                (RotationStep::Retire, RetireTarget::Candidate) => {
                    let out = a.retire(&o.call);
                    rt.rotation_record_cleanup(BROKER_A, job, out).unwrap();
                }
                (RotationStep::Retire, RetireTarget::Old) => {
                    let out = a.retire(&o.call);
                    rt.rotation_report(BROKER_A, job, RotationReport::Retired(out))
                        .unwrap();
                }
                _ => panic!("unexpected order"),
            }
        }
    }
}

fn old_is_retiring(rt: &Runtime) -> bool {
    rt.inspect_secret(ADMIN, KEY)
        .unwrap()
        .iter()
        .any(|i| i.version == 1 && i.state == crate::vault::EntryState::Retiring)
}

fn tick(rt: &Runtime) -> Result<A, Refusal> {
    let mut v = rt.scheduled_rotation_tick().unwrap();
    assert_eq!(v.len(), 1);
    v.remove(0).action
}

fn jobs(rt: &Runtime) -> Vec<RotationJobView> {
    rt.rotation_jobs(ADMIN).unwrap()
}

fn started(a: Result<A, Refusal>) -> [u8; 16] {
    match a {
        Ok(A::Started { job }) => job,
        other => panic!("want Started, got {other:?}"),
    }
}

/// Ticks and runs the broker until the tick has nothing new to order. An
/// overlap that has not ended is waited out by moving the test clock.
fn run_to_rest(e: &Env, rt: &Runtime, fake: &Fake) -> Result<A, Refusal> {
    let mut last = tick(rt);
    for _ in 0..16 {
        if let Ok(A::Overlapping { until, .. }) = last {
            at(e, until);
        }
        broker(rt, fake);
        let next = tick(rt);
        let same = next == last;
        last = next;
        if same
            && !matches!(
                last,
                Ok(A::Ordered { .. } | A::Started { .. } | A::Activated { .. })
            )
        {
            break;
        }
    }
    last
}

// ---- due, walk, no double rotation ---------------------------------------------

#[test]
fn a_due_schedule_rotates_once_through_every_step_and_only_then_says_complete() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    let fake = Fake::new();
    at(&e, ANCHOR - 1);
    assert_eq!(tick(&rt), Ok(A::NotDue));
    assert!(jobs(&rt).is_empty());
    at(&e, ANCHOR);
    let job = started(tick(&rt));
    // The same tick again does nothing new: the stage intent is ordered once.
    assert_eq!(
        tick(&rt),
        Ok(A::Ordered {
            job,
            step: RotationStep::Stage
        })
    );
    assert_eq!(tick(&rt), Ok(A::InFlight { job }));
    broker(&rt, &fake);
    assert_eq!(
        tick(&rt),
        Ok(A::Ordered {
            job,
            step: RotationStep::Canary
        })
    );
    broker(&rt, &fake);
    assert_eq!(tick(&rt), Ok(A::Activated { job }));
    // The old version stays until the overlap cap ends.
    let until = rt.rotation_job(ADMIN, job).unwrap().started.max(ANCHOR) + OVERLAP;
    assert_eq!(tick(&rt), Ok(A::Overlapping { job, until }));
    assert!(old_is_retiring(&rt));
    at(&e, until);
    assert_eq!(
        tick(&rt),
        Ok(A::Ordered {
            job,
            step: RotationStep::Retire
        })
    );
    // Not complete until the provider confirmed the retire.
    assert!(!rt.rotation_job(ADMIN, job).unwrap().rotated);
    broker(&rt, &fake);
    assert_eq!(tick(&rt), Ok(A::Complete { job }));
    assert_eq!(fake.calls(), ["stage", "canary", "retire-old"]);
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert!(v.rotated && v.activated);
    // Every later tick in the window and after it is a no-op: one job.
    at(&e, ANCHOR + OVERLAP + 5);
    assert_eq!(tick(&rt), Ok(A::Complete { job }));
    at(&e, ANCHOR + WINDOW + 50);
    assert_eq!(tick(&rt), Ok(A::Complete { job }));
    assert_eq!(jobs(&rt).len(), 1);
    // The next interval starts a new job.
    at(&e, ANCHOR + INTERVAL);
    let second = started(tick(&rt));
    assert_ne!(second, job);
    assert_eq!(jobs(&rt).len(), 2);
}

#[test]
fn a_missed_window_starts_nothing_and_the_next_one_does() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    at(&e, ANCHOR + WINDOW);
    assert_eq!(tick(&rt), Ok(A::Missed));
    at(&e, ANCHOR + INTERVAL - 1);
    assert_eq!(tick(&rt), Ok(A::Missed));
    assert!(jobs(&rt).is_empty());
    at(&e, ANCHOR + INTERVAL);
    started(tick(&rt));
}

#[test]
fn a_job_before_activation_stops_when_its_window_closes_but_a_retire_continues() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    let fake = Fake::new();
    at(&e, ANCHOR);
    let job = started(tick(&rt));
    at(&e, ANCHOR + WINDOW);
    assert_eq!(tick(&rt), Ok(A::WindowClosed { job }));
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Requested
    );
    // A job that activated in the window still retires after it.
    let e2 = env();
    let rt2 = stocked_with(cfg_with(&e2, vec![sched(KEY, 1)]), &e2);
    at(&e2, ANCHOR);
    let job2 = started(tick(&rt2));
    for _ in 0..2 {
        tick(&rt2).unwrap();
        broker(&rt2, &fake);
    }
    assert_eq!(tick(&rt2), Ok(A::Activated { job: job2 }));
    at(&e2, ANCHOR + WINDOW + 100);
    assert_eq!(
        tick(&rt2),
        Ok(A::Ordered {
            job: job2,
            step: RotationStep::Retire
        })
    );
}

// ---- provider failure: the old credential stays and nothing says rotated -------

/// A scheduled rotation fails at the provider. Returns the first property
/// that does not hold.
fn failed_stage_walk(defeat_done: bool) -> Result<(), String> {
    let e = env();
    let mut c = cfg_with(&e, vec![sched(KEY, 1)]);
    c.defeat_schedule_done = defeat_done;
    let rt = stocked_with(c, &e);
    let fake = Fake::new();
    *fake.stage.lock().unwrap() = StageOutcome::Failed;
    at(&e, ANCHOR);
    let last = run_to_rest(&e, &rt, &fake);
    match last {
        Ok(A::GaveUp { attempts: 2 }) => {}
        other => return Err(format!("the tick said {other:?}, want GaveUp")),
    }
    let all = jobs(&rt);
    // One try and one retry, both failed.
    if all.len() != 2 || all.iter().any(|j| j.state != RotationState::Failed) {
        return Err(format!("jobs: {all:?}"));
    }
    if all
        .iter()
        .any(|j| j.rotated || j.activated || j.issued_version != 1)
    {
        return Err("a failed job read as rotated or issued the new version".into());
    }
    if !old_version_is_active(&rt, 1) {
        return Err("the old credential is not active".into());
    }
    if fake.calls().contains(&"retire-old") {
        return Err("the old version was retired after a failed stage".into());
    }
    Ok(())
}

#[test]
fn a_provider_failure_at_stage_leaves_the_old_credential_active_and_never_rotated() {
    failed_stage_walk(false).unwrap();
}

#[test]
fn defeat_run_a_tick_that_calls_a_failed_rotation_done_is_caught() {
    let err = failed_stage_walk(true).expect_err("the walk missed a false Complete");
    assert!(err.contains("want GaveUp"), "{err}");
}

#[test]
fn a_canary_failure_fails_the_job_cleans_up_the_candidate_and_keeps_the_old_credential() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 0)]), &e);
    let fake = Fake::new();
    *fake.canary.lock().unwrap() = CanaryOutcome::Failed;
    at(&e, ANCHOR);
    let last = run_to_rest(&e, &rt, &fake);
    assert_eq!(last, Ok(A::GaveUp { attempts: 1 }));
    let v = &jobs(&rt)[0];
    assert!(!v.rotated && !v.activated && v.state == RotationState::Failed);
    assert!(old_version_is_active(&rt, 1));
    assert_eq!(fake.calls(), ["stage", "canary", "retire-candidate"]);
}

#[test]
fn a_failed_retire_is_retried_within_the_bound_then_waits_for_a_human() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    let fake = Fake::new();
    *fake.retire_old.lock().unwrap() = RevokeOutcome::Failed;
    at(&e, ANCHOR);
    let last = run_to_rest(&e, &rt, &fake);
    let job = jobs(&rt)[0].clone();
    assert_eq!(last, Ok(A::NeedsHuman { job: job.job_id }));
    assert_eq!(job.state, RotationState::Retiring);
    assert!(!job.rotated, "a failed retire is never reported rotated");
    assert_eq!(job.retire_status, RetireStatus::Failed);
    // First attempt plus one retry, and no third one on later ticks.
    assert_eq!(
        fake.calls().iter().filter(|c| **c == "retire-old").count(),
        2
    );
    at(&e, ANCHOR + OVERLAP + 10);
    assert_eq!(tick(&rt), Ok(A::NeedsHuman { job: job.job_id }));
    broker(&rt, &fake);
    assert_eq!(
        fake.calls().iter().filter(|c| **c == "retire-old").count(),
        2
    );
}

// ---- adapters without coverage are refused by name -----------------------------

fn no_canary_walk(defeat_coverage: bool) -> Result<(), String> {
    let e = env();
    let mut c = cfg_with(&e, vec![sched("/app/bare", 1)]);
    c.defeat_schedule_coverage = defeat_coverage;
    let rt = stocked_with(c, &e);
    at(&e, ANCHOR);
    let r = tick(&rt);
    if r != Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter)) {
        return Err(format!("not refused by name: {r:?}"));
    }
    if !jobs(&rt).is_empty() {
        return Err("a job was started on an adapter with no canary".into());
    }
    Ok(())
}

#[test]
fn a_schedule_on_an_adapter_without_a_canary_is_refused_and_starts_nothing() {
    no_canary_walk(false).unwrap();
}

#[test]
fn defeat_run_a_skipped_coverage_check_starts_a_job_on_an_adapter_without_a_canary() {
    let err = no_canary_walk(true).expect_err("the walk missed the bypass");
    assert!(err.contains("not refused by name"), "{err}");
}

#[test]
fn each_adapter_is_judged_by_its_own_coverage_list() {
    let e = env();
    let mut c = cfg_with(&e, vec![]);
    let gate = |c: &Config, id: &str, tier: u8| coverage_gate(c, id, tier);
    // The Postgres adapter ships stage, canary and retire.
    c.rotation_adapters
        .insert("prov-a".into(), "postgres-role-password".into());
    assert_eq!(gate(&c, "prov-a", 1), Ok(()));
    // The GitHub App key is not rotatable by API: no retirement.
    c.rotation_adapters
        .insert("prov-a".into(), "github-app-private-key".into());
    assert_eq!(
        gate(&c, "prov-a", 1),
        Err(Refusal::Schedule(ScheduleFault::NoRetirement))
    );
    // An adapter with a retire but no canary, and one with no retire.
    c.rotation_adapters
        .insert("prov-a".into(), "fixture-no-canary".into());
    assert_eq!(
        gate(&c, "prov-a", 1),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    c.rotation_adapters
        .insert("prov-a".into(), "fixture-no-retire".into());
    assert_eq!(
        gate(&c, "prov-a", 1),
        Err(Refusal::Schedule(ScheduleFault::NoRetirement))
    );
    // A name no list knows, and an identity with no adapter named.
    c.rotation_adapters.insert("prov-a".into(), "other".into());
    assert_eq!(
        gate(&c, "prov-a", 1),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    assert_eq!(
        gate(&c, "prov-zzz", 1),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    // A named adapter the operator did not enable for rotation.
    c.rotation_adapters
        .insert("prov-b".into(), "fixture-rotation".into());
    assert_eq!(
        gate(&c, "prov-b", 1),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    // Tier 2 is refused whatever the adapter ships.
    c.rotation_adapters
        .insert("prov-a".into(), "fixture-rotation".into());
    assert_eq!(gate(&c, "prov-a", 1), Ok(()));
    assert_eq!(
        gate(&c, "prov-a", 2),
        Err(Refusal::Schedule(ScheduleFault::Tier2NeedsQuorum))
    );
}

#[test]
fn a_secret_whose_provider_has_no_rotation_adapter_is_refused_by_name() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched("/app/noadapter", 1)]), &e);
    at(&e, ANCHOR);
    assert_eq!(
        tick(&rt),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    let e2 = env();
    let rt2 = stocked_with(cfg_with(&e2, vec![sched("/app/missing", 1)]), &e2);
    at(&e2, ANCHOR);
    assert_eq!(
        tick(&rt2),
        Err(Refusal::Schedule(ScheduleFault::NoSuchSecret))
    );
    assert!(jobs(&rt).is_empty());
}

// ---- the schedule is bounded and never widens policy ---------------------------

#[test]
fn an_unbounded_schedule_or_a_non_administrator_actor_is_refused() {
    let bad = |f: &dyn Fn(&mut RotationSchedule)| {
        let e = env();
        let mut s = sched(KEY, 1);
        f(&mut s);
        let rt = stocked_with(cfg_with(&e, vec![s]), &e);
        at(&e, ANCHOR);
        let r = tick(&rt);
        assert_eq!(r, Err(Refusal::Schedule(ScheduleFault::BadSchedule)));
        assert!(jobs(&rt).is_empty());
    };
    bad(&|s| s.window_secs = INTERVAL + 1);
    bad(&|s| s.window_secs = 0);
    bad(&|s| s.interval_secs = 1);
    bad(&|s| s.max_retries = MAX_SCHEDULE_RETRIES + 1);
    bad(&|s| s.job_deadline_secs = 0);
    bad(&|s| s.path = "/app/**".into());
    bad(&|s| s.actor_uid = APP);
    bad(&|s| s.id = "has space".into());
    // Two schedules of one id: the second is refused.
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1), sched("/app/bare", 1)]), &e);
    at(&e, ANCHOR);
    let out = rt.scheduled_rotation_tick().unwrap();
    assert_eq!(
        out[1].action,
        Err(Refusal::Schedule(ScheduleFault::BadSchedule))
    );
}

#[test]
fn a_schedule_never_widens_policy_the_actor_must_be_allowed_to_rotate_the_path() {
    let e = env();
    let mut s = sched(KEY, 1);
    // An administrator that typed policy does not let rotate this path.
    s.actor_uid = ADMIN_NO_RULE;
    let rt = stocked_with(cfg_with(&e, vec![s]), &e);
    at(&e, ANCHOR);
    assert!(matches!(tick(&rt), Err(Refusal::Policy(_))));
    assert!(jobs(&rt).is_empty());
    // A policy without any Rotate rule stops the schedule too.
    let mut e2 = env();
    e2.rotate_rule = false;
    let rt = stocked_with(cfg_with(&e2, vec![sched(KEY, 1)]), &e2);
    at(&e2, ANCHOR);
    assert!(matches!(tick(&rt), Err(Refusal::Policy(_))));
    assert!(jobs(&rt).is_empty());
}

#[test]
fn a_policy_that_stops_allowing_rotation_stops_a_job_already_started() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    at(&e, ANCHOR);
    let job = started(tick(&rt));
    // A new policy epoch without the Rotate rule.
    let mut e2 = env();
    e2.rotate_rule = false;
    let mut p = std_policy(&e2);
    p.policy_epoch = 8;
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    assert!(matches!(tick(&rt), Err(Refusal::Policy(_))));
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Requested
    );
}

// ---- crash and restart ---------------------------------------------------------

#[test]
fn a_restart_mid_rotation_never_starts_a_second_rotation_and_never_retries_an_unknown_effect() {
    let e = env();
    let c = || cfg_with(&e, vec![sched(KEY, 3)]);
    let rt = stocked_with(c(), &e);
    let fake = Fake::new();
    at(&e, ANCHOR);
    let job = started(tick(&rt));
    // Crash between starting and ordering: the restart continues this job.
    drop(rt);
    let rt = reopen_with(c());
    assert_eq!(
        tick(&rt),
        Ok(A::Ordered {
            job,
            step: RotationStep::Stage
        })
    );
    // The provider call is made and core never hears: crash with the effect
    // in flight. The restart finds an unknown outcome and a tick waits.
    let RotationOrder { call, .. } = rt.rotation_orders(BROKER_A).unwrap().remove(0);
    let _ = fake.stage_rotation(&call);
    drop(rt);
    let rt = reopen_with(c());
    for t in [ANCHOR + 1, ANCHOR + WINDOW + 1, ANCHOR + INTERVAL - 1] {
        at(&e, t);
        assert_eq!(tick(&rt), Ok(A::NeedsHuman { job }), "at {t}");
    }
    assert_eq!(jobs(&rt).len(), 1);
    // A second crash changes nothing.
    drop(rt);
    let rt = reopen_with(c());
    assert_eq!(tick(&rt), Ok(A::NeedsHuman { job }));
    assert_eq!(jobs(&rt).len(), 1);
    assert_eq!(fake.calls(), ["stage"]);
}

#[test]
fn a_restart_after_a_completed_rotation_does_not_rotate_again_in_the_window() {
    let e = env();
    let c = || cfg_with(&e, vec![sched(KEY, 1)]);
    let rt = stocked_with(c(), &e);
    let fake = Fake::new();
    at(&e, ANCHOR);
    let last = run_to_rest(&e, &rt, &fake);
    let Ok(A::Complete { job }) = last else {
        panic!("{last:?}")
    };
    drop(rt);
    let rt = reopen_with(c());
    at(&e, ANCHOR + OVERLAP + 30);
    assert_eq!(tick(&rt), Ok(A::Complete { job }));
    assert_eq!(jobs(&rt).len(), 1);
    assert_eq!(fake.calls(), ["stage", "canary", "retire-old"]);
}

// ---- the view, the audit of a tick's own refusal, and the daemon's timer -------

/// Every audit record of a scheduler-only refusal, read from the journal.
fn schedule_audits(e: &Env) -> Vec<crate::audit::AuditRecord> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&e.cfg().dir.join("journal.log"), |_, a| {
        if let Some(sa) = a {
            let r = crate::audit::AuditRecord::decode(&sa.bytes).unwrap();
            if r.action == AuditAction::ScheduleRefused as u8 {
                out.push(r);
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

fn views(rt: &Runtime) -> Vec<super::super::ScheduleView> {
    rt.rotation_schedules(ADMIN).unwrap()
}

#[test]
fn the_view_shows_next_due_the_last_result_and_the_refusal_a_tick_returned() {
    let e = env();
    let mut bad = sched("/app/noadapter", 1);
    bad.id = "no-adapter".into();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1), bad]), &e);
    let fake = Fake::new();
    // Before any tick nothing is shown as done.
    at(&e, ANCHOR - 10);
    let v = views(&rt);
    assert_eq!(v.len(), 2);
    assert_eq!(
        (v[0].id.as_str(), v[1].id.as_str()),
        ("nightly", "no-adapter")
    );
    assert!(v.iter().all(|r| r.last.is_none() && r.last_tick == 0));
    assert_eq!(v[0].next_due, ANCHOR);
    // A tick: the first schedule starts, the second is refused by name.
    at(&e, ANCHOR + 5);
    let out = rt.scheduled_rotation_tick().unwrap();
    let job = started(out[0].action.clone());
    let v = views(&rt);
    assert_eq!(v[0].last, Some(Ok(A::Started { job })));
    assert_eq!(v[0].last_tick, ANCHOR + 5);
    assert_eq!(
        v[1].last,
        Some(Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter)))
    );
    // The window has a job: the next one is due an interval after its start.
    assert_eq!(v[0].next_due, ANCHOR + INTERVAL);
    // The wire form carries the result name, the job and the refusal code.
    let w = crate::rotation_wire::schedule_to_wire(&v[0]);
    assert_eq!(
        (w.last_result.as_str(), w.last_job, w.refusal),
        ("started", job, 0)
    );
    let w = crate::rotation_wire::schedule_to_wire(&v[1]);
    assert_eq!((w.last_result.as_str(), w.refusal), ("refused", 140));
    // A caller that is neither administrator, responder nor monitor sees nothing.
    assert_eq!(rt.rotation_schedules(APP), Err(Refusal::Unauthorized));
    // The view is not state: a restart shows no last result, and a tick still
    // starts no second job because the journal holds the first.
    drop(rt);
    let rt = reopen_with(cfg_with(&e, vec![sched(KEY, 1)]));
    assert!(views(&rt)[0].last.is_none());
    assert_eq!(
        tick(&rt),
        Ok(A::Ordered {
            job,
            step: RotationStep::Stage
        })
    );
    assert_eq!(jobs(&rt).len(), 1);
    let _ = fake;
}

#[test]
fn a_refusal_only_the_tick_returns_is_audited_once_not_once_per_tick() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched("/app/noadapter", 1)]), &e);
    at(&e, ANCHOR);
    for _ in 0..5 {
        assert_eq!(
            tick(&rt),
            Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
        );
    }
    let a = schedule_audits(&e);
    assert_eq!(a.len(), 1, "a standing refusal fills the journal");
    assert_eq!(a[0].principal_uid, ADMIN);
    assert_eq!(a[0].outcome, crate::audit::OUTCOME_DENIED_BASE + 140);
    assert_ne!(a[0].session_id, [0; 16]);
    // A restart shows the refusal again and audits it once more.
    drop(rt);
    let rt = reopen_with(cfg_with(&e, vec![sched("/app/noadapter", 1)]));
    let _ = tick(&rt);
    let _ = tick(&rt);
    assert_eq!(schedule_audits(&e).len(), 2);
}

#[test]
fn the_timer_ticks_on_its_period_from_the_injected_clock_and_starts_one_job() {
    let e = env();
    let rt = Arc::new(stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e));
    at(&e, ANCHOR - 1);
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&lines);
    let mut timer = crate::rotation_timer::RotationTimer::start(
        Arc::clone(&rt),
        Duration::from_millis(50),
        Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_string())),
    )
    .unwrap();
    let wait = |what: &str, ok: &dyn Fn() -> bool| {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(std::time::Instant::now() < until, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait("a first tick", &|| !lines.lock().unwrap().is_empty());
    assert!(jobs(&rt).is_empty(), "nothing is due before the anchor");
    at(&e, ANCHOR);
    wait("a job", &|| !jobs(&rt).is_empty());
    // Many more ticks: still one job, and the unchanged result is not logged
    // again each tick.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(jobs(&rt).len(), 1);
    let n = lines.lock().unwrap().len();
    assert!(
        n <= 4,
        "one line per change, got {n}: {:?}",
        lines.lock().unwrap()
    );
    timer.stop();
    // The timer let go of the runtime: the store can close.
    drop(timer);
    let Ok(rt) = Arc::try_unwrap(rt) else {
        panic!("the timer kept the runtime")
    };
    rt.shutdown_clean().unwrap();
}

/// ADR 0010: a tick whose refusal cannot be recorded is `JournalFault`, and a
/// later tick records it.
#[test]
fn a_tick_s_refusal_the_journal_cannot_record_is_not_reported() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched("/app/noadapter", 1)]), &e);
    at(&e, ANCHOR);
    let fail = rt.journal_fail_appends();
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.scheduled_rotation_tick().err(),
        Some(Refusal::JournalFault)
    );
    fail.store(false, Ordering::SeqCst);
    assert_eq!(views(&rt)[0].last, None);
    assert!(schedule_audits(&e).is_empty());
    assert_eq!(
        tick(&rt),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    assert_eq!(schedule_audits(&e).len(), 1);
}

/// ADR 0010: a tick whose step cannot be written is `JournalFault`, and a
/// later tick takes the step.
#[test]
fn a_tick_s_step_the_journal_cannot_record_ends_the_tick_by_name() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    at(&e, ANCHOR);
    let fail = rt.journal_fail_appends();
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.scheduled_rotation_tick().err(),
        Some(Refusal::JournalFault)
    );
    fail.store(false, Ordering::SeqCst);
    assert_eq!(views(&rt)[0].last, None);
    assert!(jobs(&rt).is_empty());
    started(tick(&rt));
}

/// A failed random source leaves a tick's refusal without a record, so the
/// tick does not remember it and a later tick records it.
#[test]
fn a_refusal_the_random_source_leaves_unrecorded_is_not_remembered() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched("/app/noadapter", 1)]), &e);
    at(&e, ANCHOR);
    rt.fail_random(true);
    assert_eq!(
        rt.scheduled_rotation_tick().err(),
        Some(Refusal::Unavailable)
    );
    rt.fail_random(false);
    assert_eq!(views(&rt)[0].last, None);
    assert!(schedule_audits(&e).is_empty());
    assert_eq!(
        tick(&rt),
        Err(Refusal::Schedule(ScheduleFault::UnsupportedAdapter))
    );
    assert_eq!(schedule_audits(&e).len(), 1);
}

/// The same for a step's own refusal: its failed record reads as
/// `Unavailable`, which the tick returns and does not remember.
#[test]
fn a_step_refusal_the_random_source_leaves_unrecorded_is_not_remembered() {
    let e = env();
    let rt = stocked_with(cfg_with(&e, vec![sched(KEY, 1)]), &e);
    rt.deny(RESPONDER, Scope::Principal(ADMIN)).ok();
    at(&e, ANCHOR);
    rt.fail_random(true);
    assert_eq!(tick(&rt), Err(Refusal::Unavailable));
    rt.fail_random(false);
    assert_eq!(views(&rt)[0].last, None);
}
