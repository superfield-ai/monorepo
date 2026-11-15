//! Reconciling an unknown rotation outcome (ADR 0007), against a LOCAL
//! FIXTURE PROVIDER.
//!
//! Honest scope: the provider is an in-process object that records which
//! operation ids it acted on and answers `inspect` from that record. No real
//! provider has an operation lookup proven here, and nothing here touches a
//! network. One host UID. A crash is a dropped `Runtime` over the same journal.
//! The process-level tests with the real daemon, broker and ctl are in
//! `tests/rotation_process.rs`.

use std::collections::BTreeMap;

use super::*;
use crate::provider::{handle_digest, InspectOutcome};
use crate::vault::EntryState;

/// What `inspect` answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// The truth: the operations the provider acted on.
    Truth,
    /// A failure or a timeout: nothing is learned.
    Unknown,
    Unsupported,
}

struct Prov {
    /// Whether an effect that is then reported lost took effect at the provider.
    acts: Mutex<bool>,
    ask: Mutex<Ask>,
    /// Whether the adapter can return a found candidate's bytes.
    bytes: Mutex<bool>,
    acted: Mutex<BTreeMap<[u8; 16], &'static str>>,
    calls: Mutex<Vec<&'static str>>,
}

const HANDLE: &[u8] = b"candidate-handle";

impl Prov {
    fn new() -> Prov {
        Prov {
            acts: Mutex::new(true),
            ask: Mutex::new(Ask::Truth),
            bytes: Mutex::new(true),
            acted: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    fn act(&self, op: [u8; 16], what: &'static str, call: &'static str) {
        self.calls.lock().unwrap().push(call);
        if *self.acts.lock().unwrap() {
            self.acted.lock().unwrap().insert(op, what);
        }
    }
}

impl ProviderAdapter for Prov {
    fn capabilities(&self, _: &str) -> Option<ProviderCapabilities> {
        Some(caps())
    }
    fn mint(
        &self,
        _: &crate::provider::MintIntent,
    ) -> Result<crate::provider::ProviderGrant, ProviderError> {
        Err(ProviderError::NotIssued)
    }
    fn revoke(&self, _: &[u8], _: &[u8; 16]) -> RevokeOutcome {
        RevokeOutcome::Unsupported
    }
    /// The effect happens and the reply is lost.
    fn stage_rotation(&self, c: &RotationCall) -> StageOutcome {
        self.act(c.operation_id, "stage", "stage");
        StageOutcome::Ambiguous
    }
    fn canary(&self, c: &RotationCall) -> CanaryOutcome {
        self.act(c.operation_id, "canary", "canary");
        CanaryOutcome::Ambiguous
    }
    fn retire(&self, c: &RotationCall) -> RevokeOutcome {
        match c.target {
            RetireTarget::Old => self.act(c.operation_id, "retire", "retire-old"),
            RetireTarget::Candidate => self.calls.lock().unwrap().push("retire-candidate"),
        }
        RevokeOutcome::Pending
    }
    fn inspect(&self, op: &[u8; 16]) -> InspectOutcome {
        self.calls.lock().unwrap().push("inspect");
        match *self.ask.lock().unwrap() {
            Ask::Unknown => InspectOutcome::Unknown,
            Ask::Unsupported => InspectOutcome::Unsupported,
            Ask::Truth => match self.acted.lock().unwrap().get(op) {
                Some(&"stage") => InspectOutcome::Issued {
                    handle: Zeroizing::new(HANDLE.to_vec()),
                    provider_expires_at: 0,
                },
                Some(_) => InspectOutcome::Issued {
                    handle: Zeroizing::new(b"done".to_vec()),
                    provider_expires_at: 0,
                },
                None => InspectOutcome::NotIssued,
            },
        }
    }
    fn candidate_secret(
        &self,
        _: &RotationCall,
        handle: &[u8],
    ) -> Option<ccsd_protocol::SecretBytes> {
        assert_eq!(handle, HANDLE);
        self.bytes
            .lock()
            .unwrap()
            .then(|| ccsd_protocol::SecretBytes::new(CANDIDATE_SECRET.to_vec()))
    }
}

/// Runs one provider effect whose reply is lost: the order, the adapter, the
/// broker's `Ambiguous` report. The job is `outcome_unknown` after it.
fn lose(rt: &Runtime, p: &Prov, job: [u8; 16], s: RotationStep) -> RotationJobView {
    let RotationAdvance::Order(call) = rt.rotation_advance(ADMIN, job, s).unwrap() else {
        panic!("{s:?} is a provider effect")
    };
    match s {
        RotationStep::Stage => drop(p.stage_rotation(&call)),
        RotationStep::Canary => drop(p.canary(&call)),
        RotationStep::Retire => drop(p.retire(&call)),
        _ => unreachable!(),
    }
    let v = rt
        .rotation_report(BROKER_A, job, RotationReport::Ambiguous)
        .unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    v
}

/// A good effect, with the stand-in that settles it.
fn good(rt: &Runtime, job: [u8; 16], s: RotationStep) {
    match s {
        RotationStep::Stage => {
            let secret = ccsd_protocol::SecretBytes::new(CANDIDATE_SECRET.to_vec());
            rt.rotation_advance(ADMIN, job, s).unwrap();
            rt.rotation_report_candidate(BROKER_A, job, handle_digest(HANDLE), secret)
                .unwrap();
        }
        RotationStep::Canary => {
            rt.rotation_advance(ADMIN, job, s).unwrap();
            rt.rotation_report(BROKER_A, job, RotationReport::CanaryPassed)
                .unwrap();
        }
        RotationStep::Activate => {
            rt.rotation_advance(ADMIN, job, s).unwrap();
        }
        _ => unreachable!(),
    }
}

fn states(rt: &Runtime) -> Vec<(u64, EntryState)> {
    let mut v: Vec<_> = rt
        .inspect_secret(ADMIN, KEY)
        .unwrap()
        .iter()
        .map(|i| (i.version, i.state))
        .collect();
    v.sort_by_key(|x| x.0);
    v
}

fn reconcile(rt: &Runtime, p: &Prov, job: [u8; 16]) -> Result<RotationJobView, Refusal> {
    reconcile_with_adapter(rt, p, ADMIN, BROKER_A, job)
}

#[test]
fn a_stage_whose_reply_was_lost_after_the_candidate_was_created_is_found_and_staged() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    let v = lose(&rt, &p, job, RotationStep::Stage);
    // A candidate may exist and core cannot name it: the job says so.
    assert!(v.cleanup_unconfirmed && v.candidate == [0; 32], "{v:?}");
    // Nothing is retried and nothing is issued from the unknown candidate.
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    let v = reconcile(&rt, &p, job).unwrap();
    assert_eq!(v.state, RotationState::Staged, "{v:?}");
    assert_eq!(v.candidate, handle_digest(HANDLE));
    assert!(!v.cleanup_unconfirmed && v.in_flight.is_none() && !v.activated);
    assert_eq!(p.calls(), ["stage", "inspect"], "the stage ran once");
    // The recovered bytes are the vault's candidate, not issued yet.
    assert_eq!(
        states(&rt),
        [(1, EntryState::Active), (2, EntryState::Candidate)]
    );
    // The job goes on from `staged` as any other.
    good(&rt, job, RotationStep::Canary);
    good(&rt, job, RotationStep::Activate);
    assert_eq!(
        states(&rt),
        [(1, EntryState::Retiring), (2, EntryState::Active)]
    );
    // A crash after the reconcile keeps it.
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Active
    );
}

#[test]
fn a_reconcile_is_one_journaled_and_audited_step_by_the_administrator() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    let unknown = lose(&rt, &p, job, RotationStep::Stage);
    assert_eq!(unknown.in_flight, None);
    reconcile(&rt, &p, job).unwrap();
    rt.shutdown_clean().unwrap();
    let mut key = None;
    let mut steps = Vec::new();
    let _j = Journal::open(&e.cfg().dir.join("journal.log"), |ev, audit| {
        if let Event::Started { audit_key, .. } = ev {
            key = Some(*audit_key);
        }
        if let Event::RotationStep {
            intent,
            state,
            operation_id,
            actor_uid,
            ..
        } = ev
        {
            steps.push((*intent, *state, *operation_id, *actor_uid, audit.cloned()));
        }
        Ok(())
    })
    .unwrap();
    let vk = verifying_key(&key.unwrap()).unwrap();
    // start, stage intent, unknown, inspect intent, staged.
    let seq: Vec<(u8, u8)> = steps.iter().map(|s| (s.0, s.1)).collect();
    assert_eq!(seq, [(0, 1), (1, 1), (0, 8), (5, 8), (0, 2)]);
    let stage_op = steps[1].2;
    assert_eq!(
        steps[3].2, stage_op,
        "the inspect is keyed by the stage's operation id"
    );
    assert_eq!(steps[3].3, ADMIN, "the inspect intent is a human's order");
    assert_eq!(steps[4].3, BROKER_A);
    for s in &steps {
        let signed = s.4.as_ref().expect("every step is audited");
        assert!(signed.verify(&vk));
        let rec = AuditRecord::decode(&signed.bytes).unwrap();
        assert_eq!(rec.action, AuditAction::RotationStep as u8);
        assert_eq!(rec.session_id, job);
    }
}

#[test]
fn a_stage_the_provider_never_created_fails_the_job_with_nothing_to_clean_up() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    *p.acts.lock().unwrap() = false;
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    let v = reconcile(&rt, &p, job).unwrap();
    assert_eq!(v.state, RotationState::Failed, "{v:?}");
    assert_eq!(v.failed_from, Some(RotationState::OutcomeUnknown));
    assert!(!v.cleanup_unconfirmed && v.candidate == [0; 32] && !v.activated);
    assert_eq!(p.calls(), ["stage", "inspect"]);
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    assert!(rt.rotation_orders(BROKER_A).unwrap().is_empty());
    // The path is free again.
    rt.rotation_start(ADMIN, KEY, None, 60, 604_800).unwrap();
}

#[test]
fn a_candidate_found_without_its_bytes_fails_the_job_and_the_broker_retires_it() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    *p.bytes.lock().unwrap() = false;
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    let v = reconcile(&rt, &p, job).unwrap();
    // Core will not stage a candidate it holds no bytes for.
    assert_eq!(v.state, RotationState::Failed, "{v:?}");
    assert_eq!(v.candidate, handle_digest(HANDLE));
    assert!(v.cleanup_unconfirmed && !v.activated);
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    let orders = rt.rotation_orders(BROKER_A).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].call.target, RetireTarget::Candidate);
    assert_eq!(orders[0].call.candidate, handle_digest(HANDLE));
    let v = rt
        .rotation_record_cleanup(BROKER_A, job, RevokeOutcome::Confirmed)
        .unwrap();
    assert!(!v.cleanup_unconfirmed);
    assert!(rt.rotation_orders(BROKER_A).unwrap().is_empty());
}

#[test]
fn an_abort_of_a_reconciled_staged_job_orders_the_candidates_retirement() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    reconcile(&rt, &p, job).unwrap();
    let v = rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    assert!(v.cleanup_unconfirmed);
    // The candidate is erased from the vault and ordered retired at the provider.
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    let orders = rt.rotation_orders(BROKER_A).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].call.target, RetireTarget::Candidate);
    let v = rt
        .rotation_record_cleanup(BROKER_A, job, RevokeOutcome::Confirmed)
        .unwrap();
    assert!(!v.cleanup_unconfirmed && v.provider_status == crate::journal::REVOKE_CONFIRMED);
}

#[test]
fn a_canary_whose_reply_was_lost_returns_to_staged_and_a_human_runs_it_again() {
    for acts in [true, false] {
        let e = env();
        let rt = stocked(&e);
        let p = Prov::new();
        let job = start(&rt);
        good(&rt, job, RotationStep::Stage);
        *p.acts.lock().unwrap() = acts;
        lose(&rt, &p, job, RotationStep::Canary);
        let v = reconcile(&rt, &p, job).unwrap();
        assert_eq!(v.state, RotationState::Staged, "acts={acts}: {v:?}");
        assert_eq!(v.candidate, handle_digest(HANDLE));
        assert!(!v.activated);
        // Inspect proves no pass: the canary must run again, and activation is refused.
        assert_eq!(
            rt.rotation_advance(ADMIN, job, RotationStep::Activate),
            Err(Refusal::Rotation(RotationFault::BadState))
        );
        // The vault was not touched twice: one candidate, still not issued.
        assert_eq!(
            states(&rt),
            [(1, EntryState::Active), (2, EntryState::Candidate)]
        );
        assert_eq!(p.calls().iter().filter(|c| **c == "canary").count(), 1);
        good(&rt, job, RotationStep::Canary);
    }
}

fn to_unknown_retire(e: &Env, p: &Prov) -> (Runtime, [u8; 16]) {
    let rt = stocked(e);
    let job = start(&rt);
    good(&rt, job, RotationStep::Stage);
    good(&rt, job, RotationStep::Canary);
    good(&rt, job, RotationStep::Activate);
    let v = lose(&rt, p, job, RotationStep::Retire);
    assert!(v.activated && v.old_retiring && !v.rotated);
    // An activated job is never aborted: reconcile is the only way out.
    assert_eq!(
        rt.rotation_abort(ADMIN, job),
        Err(Refusal::Rotation(RotationFault::NotAbortable))
    );
    (rt, job)
}

#[test]
fn a_retire_whose_reply_was_lost_but_took_effect_completes_the_job() {
    let e = env();
    let p = Prov::new();
    let (rt, job) = to_unknown_retire(&e, &p);
    let v = reconcile(&rt, &p, job).unwrap();
    assert_eq!(v.state, RotationState::Complete, "{v:?}");
    assert!(v.rotated && v.activated && !v.old_retiring);
    assert_eq!(v.provider_status, crate::journal::REVOKE_CONFIRMED);
    // The old key is erased only now, with the confirmed retirement.
    assert_eq!(
        states(&rt),
        [(1, EntryState::Retired), (2, EntryState::Active)]
    );
    assert_eq!(p.calls(), ["retire-old", "inspect"], "retire ran once");
}

#[test]
fn a_retire_that_did_not_take_effect_returns_to_retiring_and_a_human_retires_again() {
    let e = env();
    let p = Prov::new();
    *p.acts.lock().unwrap() = false;
    let (rt, job) = to_unknown_retire(&e, &p);
    let v = reconcile(&rt, &p, job).unwrap();
    assert_eq!(v.state, RotationState::Retiring, "{v:?}");
    assert!(!v.rotated && v.old_retiring);
    // The old key is still kept, not issued.
    assert_eq!(
        states(&rt),
        [(1, EntryState::Retiring), (2, EntryState::Active)]
    );
    assert_eq!(p.calls().iter().filter(|c| **c == "retire-old").count(), 1);
    let v = rotate_step_with_adapter(
        &rt,
        &Fake::new(),
        ADMIN,
        BROKER_A,
        job,
        RotationStep::Retire,
    )
    .unwrap();
    assert_eq!(v.state, RotationState::Complete);
}

#[test]
fn an_inspect_that_learns_nothing_leaves_the_job_unknown_and_the_candidate_unconfirmed() {
    for ask in [Ask::Unknown, Ask::Unsupported] {
        let e = env();
        let rt = stocked(&e);
        let p = Prov::new();
        *p.ask.lock().unwrap() = ask;
        let job = start(&rt);
        lose(&rt, &p, job, RotationStep::Stage);
        let v = reconcile(&rt, &p, job).unwrap();
        assert_eq!(v.state, RotationState::OutcomeUnknown, "{v:?}");
        assert!(v.cleanup_unconfirmed && v.in_flight.is_none());
        assert_eq!(states(&rt), [(1, EntryState::Active)]);
        // Nothing retried the stage.
        assert_eq!(p.calls(), ["stage", "inspect"]);
        // The provider recovers: the next reconcile finds the candidate.
        *p.ask.lock().unwrap() = Ask::Truth;
        let v = reconcile(&rt, &p, job).unwrap();
        assert_eq!(v.state, RotationState::Staged);
    }
}

#[test]
fn an_unknown_stage_that_is_aborted_still_says_its_candidate_is_unconfirmed() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    *p.ask.lock().unwrap() = Ask::Unknown;
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    reconcile(&rt, &p, job).unwrap();
    let v = rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    assert!(v.cleanup_unconfirmed, "{v:?}");
}

#[test]
fn an_inspect_in_flight_blocks_a_second_one_until_its_deadline_then_asks_again() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    let v = rt.rotation_reconcile(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    assert_eq!(v.in_flight, Some(RotationStep::Inspect));
    assert_eq!(
        rt.rotation_reconcile(ADMIN, job),
        Err(Refusal::Rotation(RotationFault::StepPending))
    );
    // The order is the unknown stage's operation id, for the job's broker only.
    let orders = rt.rotation_orders(BROKER_A).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].step, RotationStep::Inspect);
    assert_eq!(orders[0].inspect_of, Some(RotationStep::Stage));
    assert_eq!(rt.rotation_orders(BROKER_B).unwrap(), []);
    // No answer. After the deadline another reconcile asks again.
    e.advance(ROTATION_STEP_DEADLINE_SECS + 1);
    let v = rt.rotation_reconcile(ADMIN, job).unwrap();
    assert_eq!(v.in_flight, Some(RotationStep::Inspect));
    let order = rt.rotation_orders(BROKER_A).unwrap().remove(0);
    let InspectAnswer::Candidate { digest, secret } = inspect_report(&p, &order) else {
        panic!("the fixture returns the bytes")
    };
    assert_eq!(
        rt.rotation_report_candidate(BROKER_A, job, digest, secret)
            .unwrap()
            .state,
        RotationState::Staged
    );
}

#[test]
fn a_late_inspect_answer_is_recorded_unknown_and_refused() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    rt.rotation_reconcile(ADMIN, job).unwrap();
    e.advance(ROTATION_STEP_DEADLINE_SECS + 1);
    assert_eq!(
        rt.rotation_report(BROKER_A, job, RotationReport::InspectNotFound),
        Err(Refusal::Rotation(RotationFault::Late))
    );
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(
        v.state,
        RotationState::OutcomeUnknown,
        "a late answer proves nothing"
    );
    assert!(v.in_flight.is_none() && v.cleanup_unconfirmed);
}

#[test]
fn a_restart_in_the_middle_of_a_reconcile_leaves_the_job_unknown_and_it_can_be_asked_again() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    lose(&rt, &p, job, RotationStep::Stage);
    rt.rotation_reconcile(ADMIN, job).unwrap();
    drop(rt); // crash with the inspect in flight
    let rt = e.reopen();
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown, "{v:?}");
    assert!(v.in_flight.is_none() && v.cleanup_unconfirmed);
    assert_eq!(rt.rotation_orders(BROKER_A).unwrap(), []);
    let v = reconcile(&rt, &p, job).unwrap();
    assert_eq!(v.state, RotationState::Staged);
    // And a restart after the settle keeps the vault candidate and the state.
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Staged
    );
    assert_eq!(
        states(&rt),
        [(1, EntryState::Active), (2, EntryState::Candidate)]
    );
}

#[test]
fn only_an_administrator_with_a_rotate_rule_reconciles_and_only_an_unknown_job() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    // Not unknown: refused, nothing changes.
    assert_eq!(
        rt.rotation_reconcile(ADMIN, job),
        Err(Refusal::Rotation(RotationFault::BadState))
    );
    lose(&rt, &p, job, RotationStep::Stage);
    assert_eq!(rt.rotation_reconcile(APP, job), Err(Refusal::Unauthorized));
    assert!(matches!(
        rt.rotation_reconcile(ADMIN_NO_RULE, job),
        Err(Refusal::Policy(_))
    ));
    assert_eq!(
        rt.rotation_reconcile(ADMIN, [0xee; 16]),
        Err(Refusal::Rotation(RotationFault::UnknownJob))
    );
    // An advance never inspects, and an unrequested inspect report is refused.
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Inspect),
        Err(Refusal::Rotation(RotationFault::BadState))
    );
    assert_eq!(
        rt.rotation_report(BROKER_A, job, RotationReport::InspectNotFound),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::OutcomeUnknown
    );
    // Only the job's broker answers an inspect.
    rt.rotation_reconcile(ADMIN, job).unwrap();
    assert_eq!(
        rt.rotation_report(BROKER_B, job, RotationReport::InspectNotFound),
        Err(Refusal::Unauthorized)
    );
    assert_eq!(
        rt.rotation_report(APP, job, RotationReport::InspectNotFound),
        Err(Refusal::Unauthorized)
    );
    // The wrong answer for a stage: a retire's "found" cannot stage anything.
    let v = rt
        .rotation_report(
            BROKER_A,
            job,
            RotationReport::InspectFound { candidate: [0; 32] },
        )
        .unwrap();
    assert_eq!(
        v.state,
        RotationState::OutcomeUnknown,
        "no digest, no candidate"
    );
}

#[test]
fn a_stage_in_flight_at_one_crash_and_an_inspect_in_flight_at_the_next_still_reconcile() {
    let e = env();
    let rt = stocked(&e);
    let p = Prov::new();
    let job = start(&rt);
    // The intent is durable, the provider acts, core crashes before any report.
    let RotationAdvance::Order(call) = rt
        .rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap()
    else {
        panic!("stage is a provider effect")
    };
    drop(p.stage_rotation(&call));
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::OutcomeUnknown
    );
    rt.rotation_reconcile(ADMIN, job).unwrap();
    drop(rt);
    let rt = e.reopen();
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert!(v.state == RotationState::OutcomeUnknown && v.in_flight.is_none());
    let v = reconcile(&rt, &p, job).unwrap();
    assert_eq!(v.state, RotationState::Staged, "{v:?}");
    assert_eq!(p.calls(), ["stage", "inspect"], "the stage ran once");
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Staged
    );
}
