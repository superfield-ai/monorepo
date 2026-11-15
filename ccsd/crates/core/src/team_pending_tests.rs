//! Journaled pending approval requests (ADR 0001; `ccsd-m3-pending-approvals-journaled`).
//!
//! Honest scope: library tests over one runtime and one host UID. A "restart"
//! is a dropped runtime reopened over the same journal, not a process kill or
//! a power cut. Every approver is a software key in the test process. The ADR's
//! "block pending approvals until the clock is healthy" is met only by the
//! existing rollback refusal and the wall-clock expiry of a rebuilt request.

use super::*;

fn requested(e: &Env) -> Vec<ApprovalRequest> {
    e.journal_events()
        .into_iter()
        .filter_map(|ev| match ev {
            Event::TeamRequested { request, .. } => {
                Some(ApprovalRequest::decode(&request).unwrap())
            }
            _ => None,
        })
        .collect()
}

fn approvals(e: &Env) -> usize {
    e.journal_events()
        .iter()
        .filter(|ev| matches!(ev, Event::TeamApproval { kind: 1, .. }))
        .count()
}

/// A team store with a 2-of-3 roster, and a signed bundle for a policy at
/// epoch 2 that has not been executed.
fn pending_policy(e: &Env) -> (Runtime, Vec<SoftwareApprover>, TeamRequestSpec, Vec<u8>) {
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let b = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    (rt, t, s, b)
}

#[test]
fn a_request_is_journaled_with_its_hash_and_deadline() {
    let e = env();
    let (rt, _t, _s, b) = pending_policy(&e);
    drop(rt);
    let reqs = requested(&e);
    // The roster bootstrap request, then the policy request.
    assert_eq!(reqs.len(), 2);
    let policy_req = &reqs[1];
    let bundle = Bundle::decode(&b).unwrap();
    assert_eq!(
        approval::hash(&bundle.request),
        approval::hash(&policy_req.encode())
    );
    assert_eq!(policy_req.expires_at, 10_000 + 300);
    assert_eq!(policy_req.store_incarnation, 1);
}

#[test]
fn a_still_valid_request_survives_a_restart_and_its_bundle_applies_once() {
    let e = env();
    let (rt, _t, _s, b) = pending_policy(&e);
    drop(rt);
    e.advance(100);
    let rt = e.reopen();
    let out = rt.approval_execute(ADMIN, &b).unwrap();
    assert!(!out.recorded);
    assert_eq!(out.policy_epoch, 2);
    assert_eq!(policy_epoch(&rt), 2);
    drop(rt);
    assert_eq!(approvals(&e), 1, "applied once");
}

#[test]
fn defeat_a_request_kept_in_memory_only_is_not_pending_after_a_restart() {
    let mut e = env();
    e.defeat_pending = true;
    let (rt, _t, _s, b) = pending_policy(&e);
    drop(rt);
    assert!(
        requested(&e).is_empty(),
        "the defeat skips the journal record"
    );
    let rt = e.reopen();
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::NotPending),
        "without the journaling a restart drops the request"
    );
}

#[test]
fn an_expired_request_is_refused_after_a_restart() {
    let e = env();
    let (rt, _t, _s, b) = pending_policy(&e);
    drop(rt);
    e.advance(301);
    let rt = e.reopen();
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::Expired)
    );
    assert_eq!(policy_epoch(&rt), 1);
    drop(rt);
    assert_eq!(approvals(&e), 0, "no policy record: the request expired");
}

#[test]
fn a_clock_that_ran_backwards_blocks_a_rebuilt_request() {
    let e = env();
    let (rt, _t, _s, b) = pending_policy(&e);
    drop(rt);
    e.advance(50);
    let rt = e.reopen();
    // The reopen journaled records at 10_050. A wall clock now behind them is
    // refused, never trusted.
    e.time.store(10_010, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        Refusal::ClockRollback
    );
}

#[test]
fn a_request_whose_state_moved_on_is_stale_after_a_restart() {
    let e = env();
    let (rt, t, s, b) = pending_policy(&e);
    // A second approved change of the same base executes first.
    let s2 = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "y").encode());
    run(&rt, s2, &[&t[1], &t[2]]).unwrap();
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::StalePrecondition)
    );
    assert_eq!(policy_epoch(&rt), 2);
    drop(s);
}

#[test]
fn a_retry_after_a_lost_reply_returns_the_recorded_outcome_and_applies_nothing() {
    let e = env();
    let (rt, _t, _s, b) = pending_policy(&e);
    let first = rt.approval_execute(ADMIN, &b).unwrap();
    assert!(!first.recorded);
    let journal_len = || std::fs::metadata(e.cfg().journal_path()).unwrap().len();
    let before = journal_len();
    let again = rt.approval_execute(ADMIN, &b).unwrap();
    assert!(again.recorded);
    assert_eq!(
        ApprovalOutcome {
            recorded: false,
            ..again
        },
        first
    );
    assert_eq!(
        journal_len(),
        before,
        "no record and no audit: nothing applied twice"
    );
    assert_eq!(policy_epoch(&rt), 2);
    drop(rt);
    assert_eq!(approvals(&e), 1);
}

#[test]
fn a_retry_after_a_restart_returns_the_rebuilt_outcome() {
    let e = env();
    let (rt, _t, _s, b) = pending_policy(&e);
    let first = rt.approval_execute(ADMIN, &b).unwrap();
    drop(rt);
    let rt = e.reopen();
    let again = rt.approval_execute(ADMIN, &b).unwrap();
    assert!(again.recorded);
    assert_eq!(again.operation_id, first.operation_id);
    assert_eq!(again.policy_epoch, first.policy_epoch);
    assert_eq!(again.roster_epoch, first.roster_epoch);
    assert_eq!(again.tier, first.tier);
    assert_eq!(again.signer_count, 2);
    assert!(again.signers.is_empty(), "the journal keeps the count only");
    drop(rt);
    assert_eq!(approvals(&e), 1);
}

#[test]
fn a_recorded_export_outcome_keeps_its_path_across_a_restart() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    vault_with_key(&rt);
    let recipient = approval::hash(b"recipient-public-key");
    let req = rt.approval_request(ADMIN, &export_spec(recipient)).unwrap();
    let b = bundle(&req, &[], &[&t[0], &t[1]]);
    let first = rt.approval_execute(ADMIN, &b).unwrap();
    drop(rt);
    let rt = e.reopen();
    let again = rt.approval_execute(ADMIN, &b).unwrap();
    assert_eq!(again.export, first.export);
    assert_eq!(again.export.unwrap().path, "/team/key");
}

#[test]
fn a_different_request_on_a_consumed_operation_id_is_a_replay() {
    let e = env();
    let (rt, t, s, b) = pending_policy(&e);
    rt.approval_execute(ADMIN, &b).unwrap();
    let mut other = ApprovalRequest::decode(&Bundle::decode(&b).unwrap().request).unwrap();
    other.nonce = [8; 32];
    let b2 = Bundle {
        request: other.encode(),
        payload: s.payload,
        sigs: vec![t[0].approve(&other).unwrap(), t[1].approve(&other).unwrap()],
    }
    .encode();
    assert_eq!(
        rt.approval_execute(ADMIN, &b2).unwrap_err(),
        fault(ApprovalFault::Replayed)
    );
}

#[test]
fn a_restore_drops_every_old_pending_request() {
    let src = env();
    let (rt, t) = team_store(&src);
    let s = spec(ApprovalAction::PolicyApply, team_policy(3, 1, "z").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let old = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    let (dst, rt, _report) = restore_of(&src, &rt, false);
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &old).unwrap_err(),
        Refusal::IncarnationMismatch
    );
    drop(rt);
    assert!(requested(&dst).is_empty(), "the new journal carries none");
    // Still refused after a restart of the restored store.
    let rt = dst.reopen();
    assert_eq!(
        rt.approval_execute(ADMIN, &old).unwrap_err(),
        Refusal::IncarnationMismatch
    );
}

#[test]
fn a_journaled_request_for_another_incarnation_is_corrupt_on_replay() {
    let e = env();
    let (rt, _t, _s, _b) = pending_policy(&e);
    drop(rt);
    let mut forged = requested(&e).pop().unwrap();
    forged.store_incarnation = 9;
    forged.operation_id = [5; 16];
    {
        let mut j = Journal::open(&e.cfg().journal_path(), |_, _| Ok(())).unwrap();
        j.append(
            &Event::TeamRequested {
                time: 10_001,
                actor_uid: ADMIN,
                request: forged.encode(),
            },
            None,
        )
        .unwrap();
    }
    assert!(Runtime::open(e.cfg()).is_err());
}
