//! Overlap cap tests (ADR 0007), against the LOCAL FIXTURE PROVIDER of
//! `rotation_retire_tests.rs` and a test clock.
//!
//! Honest scope: no real provider. The cap is checked against the provider
//! expiry in the lease record the fixture produced. Passing shows core's
//! refusals, its audit digest and its restart rule only.

use super::*;

const CAP: u64 = 600;

fn start_cap(rt: &Runtime, cap: u64) -> Result<RotationJobView, Refusal> {
    rt.rotation_start(ADMIN, KEY, None, 3600, cap)
}

fn stage_canary(rt: &Runtime, sts: &Sts, job: [u8; 16]) {
    rstep(rt, sts, job, RotationStep::Stage).unwrap();
    rstep(rt, sts, job, RotationStep::Canary).unwrap();
}

fn short_of(r: Result<RotationJobView, Refusal>) -> crate::runtime::OverlapShortfall {
    match r {
        Err(Refusal::OverlapShort(s)) => s,
        other => panic!("expected an overlap refusal, got {other:?}"),
    }
}

#[test]
fn a_start_needs_a_cap_within_the_configured_maximum() {
    let e = lenv();
    let mut c = cfg_for(&e, false);
    c.max_rotation_overlap_secs = 3600;
    let rt = lstocked(c);
    assert_eq!(
        start_cap(&rt, 0),
        Err(Refusal::Rotation(RotationFault::OverlapCapMissing))
    );
    assert_eq!(
        start_cap(&rt, 3601),
        Err(Refusal::Rotation(RotationFault::OverlapCapTooLarge))
    );
    assert_eq!(
        Refusal::Rotation(RotationFault::OverlapCapMissing).code(),
        70
    );
    assert_eq!(
        Refusal::Rotation(RotationFault::OverlapCapTooLarge).code(),
        71
    );
    let v = start_cap(&rt, 3600).unwrap();
    assert_eq!(v.overlap_secs, 3600);
}

#[test]
fn a_rotate_rule_may_set_a_smaller_cap() {
    let e = lenv();
    let rt = Runtime::bootstrap(cfg_for(&e, false)).unwrap();
    let mut p = lease_policy();
    p.rules
        .iter_mut()
        .find(|r| r.id == "rot")
        .unwrap()
        .constraints
        .max_rotation_overlap_secs = Some(CAP);
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(ADMIN, APP, KEY, 1, "prov-a", Zeroizing::new(ROOT.to_vec()))
        .unwrap();
    assert_eq!(
        start_cap(&rt, CAP + 1),
        Err(Refusal::Rotation(RotationFault::OverlapCapTooLarge))
    );
    assert_eq!(start_cap(&rt, CAP).unwrap().overlap_secs, CAP);
}

#[test]
fn a_rule_with_a_cap_round_trips_and_one_without_keeps_its_bytes() {
    let plain = lease_policy();
    let mut capped = lease_policy();
    capped.rules[0].constraints.max_rotation_overlap_secs = Some(CAP);
    assert_ne!(plain.encode(), capped.encode());
    let back = Policy::decode(&capped.encode()).unwrap();
    assert!(back
        .rules
        .iter()
        .any(|r| r.id == "rot" && r.constraints.max_rotation_overlap_secs == Some(CAP)));
    assert_eq!(back.encode(), capped.encode());
    assert_eq!(
        Policy::decode(&plain.encode()).unwrap().encode(),
        plain.encode()
    );
}

#[test]
fn a_lease_outliving_the_cap_blocks_activation_and_one_within_it_allows() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, false));
    let sts = Sts::new(&e, false);
    let job = start_cap(&rt, CAP).unwrap().job_id;
    let (_, long) = mint(&e, &rt, &sts, 1, 3000);
    let (_, within) = mint(&e, &rt, &sts, 2, 300);
    stage_canary(&rt, &sts, job);
    e.advance(5);
    let s = short_of(rstep(&rt, &sts, job, RotationStep::Activate));
    assert_eq!(s.lease, long);
    assert_eq!(s.cap_secs, CAP);
    assert_eq!(s.residual_secs, 3000 - 5);
    assert_eq!(s.shortfall_secs, 3000 - 5 - CAP);
    assert!(s.advice.contains("wait") && s.advice.contains("emergency"));
    assert_ne!(s.lease, within);
    assert_eq!(Refusal::OverlapShort(s).code(), 72);
    // Nothing moved: the job is not active, the provider expiry is as minted.
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::CanaryPassed);
    assert!(!v.activated);
    let l = rt.provider_leases().unwrap();
    let rec = l.iter().find(|l| l.operation_id == long).unwrap();
    assert_eq!(rec.provider_expires_at, Some(1_000 + 3000));
    // The operator waits. A job that waits past its step deadline is late, so
    // the blocked job is aborted and a new one starts once the residual is
    // within the cap.
    rt.rotation_abort(ADMIN, job).unwrap();
    e.advance(3000 - 5 - CAP);
    let job = start_cap(&rt, CAP).unwrap().job_id;
    stage_canary(&rt, &sts, job);
    let v = rstep(&rt, &sts, job, RotationStep::Activate).unwrap();
    assert!(v.activated);
}

/// Defeat run 1: without the residual-lifetime check a lease that outlives
/// the cap does not stop the activation.
#[test]
fn defeat_without_the_residual_check_activates_with_a_lease_outliving_the_cap() {
    let e = lenv();
    let mut c = cfg_for(&e, false);
    c.defeat_rotation_overlap = true;
    let rt = lstocked(c);
    let sts = Sts::new(&e, false);
    let job = start_cap(&rt, CAP).unwrap().job_id;
    mint(&e, &rt, &sts, 1, 3000);
    stage_canary(&rt, &sts, job);
    let v = rstep(&rt, &sts, job, RotationStep::Activate).unwrap();
    assert!(
        v.activated,
        "the defeat activated with a lease outliving the cap"
    );
}

#[test]
fn the_overlap_ending_retires_nothing_and_only_an_operator_retire_does() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, false));
    let sts = Sts::new(&e, false);
    let job = start_cap(&rt, CAP).unwrap().job_id;
    let (_, op) = mint(&e, &rt, &sts, 1, 400);
    stage_canary(&rt, &sts, job);
    rstep(&rt, &sts, job, RotationStep::Activate).unwrap();
    // The overlap ends, and so does the lease at the provider.
    e.advance(CAP + 1);
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Active);
    assert_eq!(v.retire_attempts, 0);
    assert_eq!(old_key(&rt), EntryState::Retiring);
    assert!(rt.rotation_orders(BROKER_A).unwrap().is_empty());
    // A restart does not retire it either, and keeps the cap.
    drop(rt);
    let rt = reopen(cfg_for(&e, false));
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Active);
    assert_eq!(v.overlap_secs, CAP);
    assert!(rt.rotation_orders(BROKER_A).unwrap().is_empty());
    assert!(rt.rotation_outstanding(ADMIN, job).unwrap().is_empty());
    let _ = op;
    // The operator's retire completes it.
    let v = rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
    assert_eq!(v.state, RotationState::Complete);
    assert_eq!(old_key(&rt), EntryState::Retired);
    // A retired version is never brought back by a later failed step.
    assert!(rstep(&rt, &sts, job, RotationStep::Stage).is_err());
    assert_eq!(old_key(&rt), EntryState::Retired);
}

/// Defeat run 2: when the overlap ending retires the old version by itself,
/// the no-automatic-retire test above fails on exactly this assertion.
#[test]
fn defeat_an_automatic_retire_moves_the_job_without_an_operator() {
    let e = lenv();
    let mut c = cfg_for(&e, false);
    c.defeat_rotation_auto_retire = true;
    let rt = lstocked(c);
    let sts = Sts::new(&e, false);
    let job = start_cap(&rt, CAP).unwrap().job_id;
    stage_canary(&rt, &sts, job);
    rstep(&rt, &sts, job, RotationStep::Activate).unwrap();
    e.advance(CAP + 1);
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_ne!(
        v.state,
        RotationState::Active,
        "the defeat retired by itself"
    );
    assert_eq!(v.state, RotationState::Retiring);
}

#[test]
fn a_lease_the_provider_cannot_revoke_is_listed_with_its_expiry_and_not_claimed_revoked() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, false));
    let sts = Sts::new(&e, false);
    let job = start_cap(&rt, 1000).unwrap().job_id;
    let (_, op) = mint(&e, &rt, &sts, 1, 900);
    stage_canary(&rt, &sts, job);
    rstep(&rt, &sts, job, RotationStep::Activate).unwrap();
    let out = rt.rotation_outstanding(ADMIN, job).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].operation_id, op);
    assert!(out[0].non_revocable);
    assert_eq!(out[0].provider_expires_at, 1_000 + 900);
    assert_ne!(out[0].revoke, RevokeState::Confirmed);
}

#[test]
fn the_cap_is_in_the_audit_detail_digest_and_the_journal() {
    let mut a = StepRec {
        time: 5,
        job_id: [1; 16],
        operation_id: [0; 16],
        identity: "prov-a".into(),
        path: KEY.into(),
        actor_uid: ADMIN,
        intent: 0,
        state: RotationState::Requested as u8,
        old_version: 1,
        new_version: 2,
        policy_epoch: 1,
        deadline: 100,
        provider_status: 0,
        lease: [0; 16],
        candidate: [0; 32],
        vault: None,
        overlap_secs: 0,
    };
    let before = a.detail();
    a.overlap_secs = CAP;
    let with = a.detail();
    assert_ne!(before, with);
    a.overlap_secs = CAP + 1;
    assert_ne!(with, a.detail());
}
