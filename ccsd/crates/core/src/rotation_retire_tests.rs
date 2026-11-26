//! Provider retirement failure and outstanding-lease tests (ADR 0007),
//! against a LOCAL FIXTURE PROVIDER.
//!
//! Honest scope: no real provider, network or credential. The fixture `Sts`
//! mints synthetic tokens, can fail or delay a retire, and in `sts_shape`
//! supports no individual revocation (the AWS STS shape). A crash is a
//! dropped `Runtime` over the same journal. One host UID. Passing shows the
//! job, its refusals and its restart rule against the fixture only.

use super::*;
use crate::policy::tests::request;
use crate::vault::EntryState;

fn set1(s: &str) -> BTreeSet<String> {
    BTreeSet::from([s.to_string()])
}

/// The rotation env's policy, with a release rule that allows a provider
/// mint of one scope for up to an hour.
fn lease_policy() -> Policy {
    let mut r = rule("rot", RuleKind::Allow, "/app/**", Constraints::default());
    r.selectors.actions = BTreeSet::from([policy::Action::Rotate]);
    r.selectors.uids = BTreeSet::from([ADMIN]);
    let mut rel = rule(
        "rel",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            max_upstream_lifetime_secs: Some(3600),
            scopes: Some(set1("contents:read")),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    );
    rel.selectors.uids = BTreeSet::from([APP]);
    let mut p = policy(vec![r, rel]);
    p.policy_epoch = 7;
    p
}

struct Sts {
    inner: Fake,
    time: Arc<AtomicU64>,
    revocable: bool,
    /// (operation id, expiry, revoked)
    tokens: Mutex<Vec<([u8; 16], u64, bool)>>,
}

impl Sts {
    fn new(e: &Env, revocable: bool) -> Sts {
        Sts {
            inner: Fake::new(),
            time: Arc::clone(&e.time),
            revocable,
            tokens: Mutex::new(Vec::new()),
        }
    }

    fn live_tokens(&self) -> usize {
        let now = self.time.load(Ordering::SeqCst);
        self.tokens
            .lock()
            .unwrap()
            .iter()
            .filter(|t| !t.2 && now < t.1)
            .count()
    }
}

impl ProviderAdapter for Sts {
    fn capabilities(&self, _: &str) -> Option<ProviderCapabilities> {
        Some(sts_caps(self.revocable))
    }
    fn mint(
        &self,
        i: &crate::provider::MintIntent,
    ) -> Result<crate::provider::ProviderGrant, ProviderError> {
        let now = self.time.load(Ordering::SeqCst);
        let expires = now + i.requested_upstream_secs;
        self.tokens
            .lock()
            .unwrap()
            .push((i.operation_id, expires, false));
        Ok(crate::provider::ProviderGrant {
            secret: Zeroizing::new(b"SYNTHETIC-STS-TOKEN-1f".to_vec()),
            handle: Zeroizing::new(i.operation_id.to_vec()),
            granted_scopes: i.scopes.clone(),
            provider_expires_at: expires,
            scope_assurance: crate::provider::ScopeAssurance::Verified,
        })
    }
    fn revoke(&self, handle: &[u8], _: &[u8; 16]) -> RevokeOutcome {
        if !self.revocable {
            return RevokeOutcome::Unsupported;
        }
        for t in self.tokens.lock().unwrap().iter_mut() {
            if t.0.as_slice() == handle {
                t.2 = true;
            }
        }
        RevokeOutcome::Confirmed
    }
    fn stage_rotation(&self, c: &RotationCall) -> StageOutcome {
        self.inner.stage_rotation(c)
    }
    fn canary(&self, c: &RotationCall) -> CanaryOutcome {
        self.inner.canary(c)
    }
    fn retire(&self, c: &RotationCall) -> RevokeOutcome {
        self.inner.retire(c)
    }
}

fn sts_caps(revocable: bool) -> ProviderCapabilities {
    let mut c = caps();
    if !revocable {
        c.revocation = RevocationMode::Unsupported;
    }
    c
}

fn cfg_for(e: &Env, revocable: bool) -> Config {
    let mut c = e.cfg();
    c.providers
        .insert("prov-a".to_string(), sts_caps(revocable));
    c
}

fn lenv() -> Env {
    let mut e = env();
    e.sources = false;
    e
}

fn lstocked(c: Config) -> Runtime {
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &lease_policy().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(ADMIN, APP, KEY, 1, "prov-a", Zeroizing::new(ROOT.to_vec()))
        .unwrap();
    rt
}

fn reopen(c: Config) -> Runtime {
    let (rt, rep) = Runtime::open(c).unwrap();
    assert!(rep.unclean_shutdown);
    rt.confirm_reconcile(RESPONDER).unwrap();
    rt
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

/// A bound session and one provider mint of `secs` upstream seconds.
fn mint(e: &Env, rt: &Runtime, sts: &Sts, n: u8, secs: u64) -> ([u8; 16], [u8; 16]) {
    let mut r = request();
    r.upstream_lifetime_secs = Some(secs);
    r.scopes = set1("contents:read");
    r.local_lifetime_secs = 60;
    let id = rt.prepare_session(APP, ids(n), r).unwrap();
    let now = e.time.load(Ordering::SeqCst);
    rt.bind_session(
        APP,
        id,
        Evidence {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            service_id: [n; 16],
            digest: [n + 7; 32],
            observed_at: now,
        },
    )
    .unwrap();
    let cred = issue_with_adapter(
        rt,
        sts,
        BROKER_A,
        id,
        MintRequest {
            path: KEY.into(),
            scopes: set1("contents:read"),
            destination: Some("api.example".into()),
            upstream_lifetime_secs: secs,
        },
        Liveness {
            incarnation_id: [n + 100; 16],
            observed_at: now,
        },
    )
    .unwrap();
    (id, cred.operation_id)
}

fn rstep(
    rt: &Runtime,
    sts: &Sts,
    job: [u8; 16],
    s: RotationStep,
) -> Result<RotationJobView, Refusal> {
    rotate_step_with_adapter(rt, sts, ADMIN, BROKER_A, job, s)
}

fn to_active(rt: &Runtime, sts: &Sts, job: [u8; 16]) {
    for s in [
        RotationStep::Stage,
        RotationStep::Canary,
        RotationStep::Activate,
    ] {
        rstep(rt, sts, job, s).unwrap();
    }
}

fn old_key(rt: &Runtime) -> EntryState {
    rt.inspect_secret(ADMIN, KEY)
        .unwrap()
        .iter()
        .find(|i| i.version == 1)
        .unwrap()
        .state
}

// ---- retirement failure is a named outcome ------------------------------------

/// Defeat run 1: the fixture's retire fails or is unsupported. The job is not
/// complete, the old credential is not reported rotated, and local and
/// provider state are separate fields.
#[test]
fn a_failed_or_unsupported_retire_is_never_reported_retired() {
    for (outcome, want) in [
        (RevokeOutcome::Failed, RetireStatus::Failed),
        (RevokeOutcome::Unsupported, RetireStatus::Unsupported),
        (RevokeOutcome::Pending, RetireStatus::Pending),
        (RevokeOutcome::Residual, RetireStatus::Residual),
    ] {
        let e = lenv();
        let rt = lstocked(cfg_for(&e, true));
        let sts = Sts::new(&e, true);
        let job = start(&rt);
        to_active(&rt, &sts, job);
        *sts.inner.retire_old.lock().unwrap() = outcome;
        let v = rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
        assert_eq!(v.state, RotationState::Retiring, "{outcome:?}");
        assert!(!v.rotated, "{outcome:?}");
        assert_eq!(v.retire_status, want);
        // Local job, local key and provider answer are three fields.
        assert!(v.old_retiring && v.activated);
        assert_eq!(v.provider_status, status_code(outcome));
        assert_eq!(old_key(&rt), EntryState::Retiring, "the old key is kept");
        // The new version is live whatever the retire did.
        assert_eq!(v.issued_version, 2);
        // A restart shows the same, and nothing was reported retired.
        drop(rt);
        let rt = reopen(cfg_for(&e, true));
        let again = rt.rotation_job(ADMIN, job).unwrap();
        assert_eq!((again.state, again.retire_status), (v.state, want));
        assert!(!again.rotated);
    }
}

#[test]
fn a_retire_with_no_answer_leaves_the_job_unknown_and_is_never_retried_automatically() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, true));
    let sts = Sts::new(&e, true);
    let job = start(&rt);
    to_active(&rt, &sts, job);
    rt.rotation_advance(ADMIN, job, RotationStep::Retire)
        .unwrap();
    // The broker cannot answer a retire: ambiguous, never failed.
    let v = rt
        .rotation_report(BROKER_A, job, RotationReport::Ambiguous)
        .unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    assert!(!v.rotated && v.old_retiring);
    assert_eq!(old_key(&rt), EntryState::Retiring);
    // A retry of an effect nobody knows the outcome of is refused by name.
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Retire),
        Err(Refusal::Rotation(RotationFault::RetryForbidden))
    );
    // The broker has no authority to order one, and a report nobody asked for
    // is refused.
    assert_eq!(
        rt.rotation_advance(BROKER_A, job, RotationStep::Retire),
        Err(Refusal::Unauthorized)
    );
    assert_eq!(
        rt.rotation_report(
            BROKER_A,
            job,
            RotationReport::Retired(RevokeOutcome::Confirmed)
        ),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
    // A restart in the middle of a retire is the same unknown.
    let e2 = lenv();
    let rt2 = lstocked(cfg_for(&e2, true));
    let job2 = start(&rt2);
    to_active(&rt2, &sts, job2);
    rt2.rotation_advance(ADMIN, job2, RotationStep::Retire)
        .unwrap();
    drop(rt2);
    let rt2 = reopen(cfg_for(&e2, true));
    let v2 = rt2.rotation_job(ADMIN, job2).unwrap();
    assert_eq!(v2.state, RotationState::OutcomeUnknown);
    assert_eq!(
        rt2.rotation_advance(ADMIN, job2, RotationStep::Retire),
        Err(Refusal::Rotation(RotationFault::RetryForbidden))
    );
}

#[test]
fn retire_retry_is_bounded_and_the_bound_survives_a_restart() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, true));
    let sts = Sts::new(&e, true);
    let job = start(&rt);
    to_active(&rt, &sts, job);
    *sts.inner.retire_old.lock().unwrap() = RevokeOutcome::Failed;
    for n in 1..=MAX_RETIRE_ATTEMPTS {
        let v = rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
        assert_eq!(v.retire_attempts, n);
        let want = if n == MAX_RETIRE_ATTEMPTS {
            RotationState::RetireExhausted
        } else {
            RotationState::Retiring
        };
        assert_eq!(v.state, want);
    }
    // The state is terminal: a further retire is refused by name.
    let refused = Err(Refusal::Rotation(RotationFault::BadState));
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Retire),
        refused
    );
    drop(rt);
    let rt = reopen(cfg_for(&e, true));
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.retire_attempts, MAX_RETIRE_ATTEMPTS);
    assert_eq!(v.state, RotationState::RetireExhausted);
    assert!(v.old_retiring && !v.rotated);
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Retire),
        refused
    );
    // The operator's way out stays open: the old key is erased by hand.
    rt.retire_secret(ADMIN, KEY, 1).unwrap();
    assert_eq!(old_key(&rt), EntryState::Retired);
}

#[test]
fn an_exhausted_retire_is_listed_and_cleared_by_an_operator_and_both_are_audited() {
    use crate::audit::{verifying_key, AuditRecord};
    let e = lenv();
    let rt = lstocked(cfg_for(&e, true));
    let sts = Sts::new(&e, true);
    let job = start(&rt);
    to_active(&rt, &sts, job);
    *sts.inner.retire_old.lock().unwrap() = RevokeOutcome::Failed;
    for _ in 0..MAX_RETIRE_ATTEMPTS {
        rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
    }
    let listed: Vec<_> = rt
        .rotation_jobs(ADMIN)
        .unwrap()
        .into_iter()
        .filter(|j| j.state == RotationState::RetireExhausted)
        .collect();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].job_id, job);
    // Only an administrator clears it.
    assert_eq!(rt.rotation_abort(APP, job), Err(Refusal::Unauthorized));
    let v = rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::RetireCleared);
    assert!(v.old_retiring && !v.rotated);
    // Cleared once: a second clear is refused.
    assert_eq!(
        rt.rotation_abort(ADMIN, job),
        Err(Refusal::Rotation(RotationFault::NotAbortable))
    );
    drop(rt);
    let mut key = None;
    let mut states = Vec::new();
    let _j = Journal::open(&e.cfg().dir.join("journal.log"), |ev, audit| {
        if let Event::Started { audit_key, .. } = ev {
            key = Some(*audit_key);
        }
        if let Event::RotationStep {
            intent: 0, state, ..
        } = ev
        {
            states.push((*state, audit.cloned()));
        }
        Ok(())
    })
    .unwrap();
    let vk = verifying_key(&key.unwrap()).unwrap();
    let tail: Vec<u8> = states.iter().rev().take(2).map(|s| s.0).collect();
    assert_eq!(
        tail,
        [
            RotationState::RetireCleared as u8,
            RotationState::RetireExhausted as u8
        ]
    );
    for s in states.iter().rev().take(2) {
        let signed = s.1.as_ref().expect("audited");
        assert!(signed.verify(&vk));
        let rec = AuditRecord::decode(&signed.bytes).unwrap();
        assert_eq!(rec.action, AuditAction::RotationStep as u8);
        assert_eq!(rec.session_id, job);
    }
    drop(_j);
    // After a restart the cleared state replays.
    let rt = reopen(cfg_for(&e, true));
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::RetireCleared
    );
}

// ---- outstanding leases and tokens of the old version -------------------------

#[test]
fn completion_is_refused_while_a_lease_of_the_old_version_is_outstanding() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, false));
    let sts = Sts::new(&e, false);
    let job = start(&rt);
    // Two tokens of the old version, one expiring first.
    let (_, op_a) = mint(&e, &rt, &sts, 1, 300);
    let (_, op_b) = mint(&e, &rt, &sts, 2, 900);
    e.advance(5);
    to_active(&rt, &sts, job);
    e.advance(5);
    // A token minted after activation drew on the new version.
    let (_, op_new) = mint(&e, &rt, &sts, 3, 3000);

    let out = rt.rotation_outstanding(ADMIN, job).unwrap();
    let ops: Vec<_> = out.iter().map(|o| o.operation_id).collect();
    let mut want = vec![op_a, op_b];
    want.sort();
    assert_eq!(ops, want);
    assert!(!ops.contains(&op_new));
    let a = out.iter().find(|o| o.operation_id == op_a).unwrap();
    assert_eq!(a.provider_expires_at, 1_000 + 300);
    assert!(a.non_revocable && a.credential_known);
    assert_eq!(sts.live_tokens(), 3);

    // The provider confirms the retire. The job still cannot complete.
    let r = rstep(&rt, &sts, job, RotationStep::Retire);
    assert_eq!(r, Err(Refusal::Rotation(RotationFault::LeasesOutstanding)));
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Retiring);
    assert!(!v.rotated && v.old_retiring);
    assert_eq!(v.retire_status, RetireStatus::BlockedByLeases);
    assert_eq!(v.provider_status, crate::journal::REVOKE_CONFIRMED);
    assert_eq!(old_key(&rt), EntryState::Retiring);

    // The provider cannot revoke one token: asking records it as unsupported
    // and nothing can report it revoked.
    rt.request_revoke(RESPONDER, op_a).unwrap();
    assert_eq!(
        rt.record_revoke(BROKER_A, op_a, RevokeOutcome::Confirmed),
        Err(Refusal::Replay)
    );
    let l = rt.provider_leases().unwrap();
    assert!(l
        .iter()
        .filter(|l| l.operation_id == op_a)
        .all(|l| l.revoke == RevokeState::Unsupported));
    assert_eq!(rt.rotation_outstanding(ADMIN, job).unwrap().len(), 2);

    // A restart keeps the listing and the refusal.
    drop(rt);
    let rt = reopen(cfg_for(&e, false));
    assert_eq!(rt.rotation_outstanding(ADMIN, job).unwrap().len(), 2);
    e.advance(400); // t = 1410: the first token is past its provider expiry
    let out = rt.rotation_outstanding(ADMIN, job).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].operation_id, op_b);
    assert_eq!(
        rstep(&rt, &sts, job, RotationStep::Retire),
        Err(Refusal::Rotation(RotationFault::LeasesOutstanding))
    );
    // Once the last one has expired at the provider, the retire completes.
    e.advance(600);
    assert!(rt.rotation_outstanding(ADMIN, job).unwrap().is_empty());
    let v = rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
    assert_eq!(v.state, RotationState::Complete);
    assert!(v.rotated && !v.old_retiring);
    assert_eq!(v.retire_status, RetireStatus::Retired);
    assert_eq!(old_key(&rt), EntryState::Retired);
    // The token minted after activation was never in the way.
    assert_eq!(sts.live_tokens(), 1);
}

#[test]
fn a_lease_the_provider_confirms_revoked_does_not_hold_completion() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, true));
    let sts = Sts::new(&e, true);
    let job = start(&rt);
    let (_, op) = mint(&e, &rt, &sts, 1, 3000);
    e.advance(5);
    to_active(&rt, &sts, job);
    assert_eq!(
        rstep(&rt, &sts, job, RotationStep::Retire),
        Err(Refusal::Rotation(RotationFault::LeasesOutstanding))
    );
    let o = rt.rotation_outstanding(ADMIN, job).unwrap();
    assert_eq!(o.len(), 1);
    assert!(!o[0].non_revocable);
    // Revoked at the provider and reported by its broker.
    rt.request_revoke(ADMIN, op).unwrap_err(); // an admin is not the lease's owner
    rt.request_revoke(RESPONDER, op).unwrap();
    assert_eq!(sts.revoke(&op, &op), RevokeOutcome::Confirmed);
    rt.record_revoke(BROKER_A, op, RevokeOutcome::Confirmed)
        .unwrap();
    assert!(rt.rotation_outstanding(ADMIN, job).unwrap().is_empty());
    let v = rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
    assert!(v.rotated);
    assert_eq!(sts.live_tokens(), 0);
}

/// Defeat run 2: without the outstanding-lease check a job completes while a
/// token of the old version is live.
#[test]
fn defeat_without_the_outstanding_check_a_job_completes_with_a_live_token() {
    let e = lenv();
    let mut c = cfg_for(&e, false);
    c.defeat_rotation_outstanding = true;
    let rt = lstocked(c);
    let sts = Sts::new(&e, false);
    let job = start(&rt);
    mint(&e, &rt, &sts, 1, 3000);
    e.advance(5);
    to_active(&rt, &sts, job);
    let v = rstep(&rt, &sts, job, RotationStep::Retire).unwrap();
    assert!(v.rotated, "the defeat completed the job");
    assert_eq!(sts.live_tokens(), 1, "a token of the old version is live");
    // The same run with the check in force is refused (test above).
}

// ---- a leaked credential on a lease the provider cannot revoke ----------------

#[test]
fn a_leak_on_a_lease_that_cannot_be_revoked_reports_unsupported_with_its_expiry() {
    let e = lenv();
    let rt = lstocked(cfg_for(&e, false));
    let sts = Sts::new(&e, false);
    let (session, op) = mint(&e, &rt, &sts, 1, 600);
    let inc = Incident {
        source: SOURCE.to_string(),
        generation: 0,
        at: Position {
            segment: 1,
            offset: 4,
        },
        length: 40,
        fingerprint: [7; 32],
        lease: Some(session),
        detector_version: ccsd_scanner::DETECTOR_VERSION,
    };
    // The store then gains a mandatory source, as a restart with a new
    // configuration does, and the monitor reports the leak.
    drop(rt);
    let mut c = cfg_for(&e, false);
    c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
    let rt = reopen(c);
    rt.record_incidents(MONITOR, std::slice::from_ref(&inc))
        .unwrap();
    // The responder asks for revocation. The provider cannot: it is recorded
    // as unsupported and never as revoked.
    rt.request_revoke(RESPONDER, op).unwrap();
    let leases = rt.provider_leases().unwrap();
    assert_eq!(leases[0].revoke, RevokeState::Unsupported);
    assert!(leases[0].non_revocable_copy);
    for reader in [RESPONDER, MONITOR] {
        let inc = rt.incident_report(reader).unwrap();
        assert_eq!(inc.len(), 1);
        assert_eq!(inc[0].provider, ProviderStatus::Unsupported);
        assert_eq!(inc[0].provider_expires_at, Some(1_000 + 600));
    }
    let work = rt.rotation_work(ADMIN).unwrap();
    assert_eq!(work[0].provider, ProviderStatus::Unsupported);
    assert_eq!(work[0].provider_expires_at, Some(1_600));
    // No path reports it revoked.
    assert_eq!(
        rt.record_revoke(BROKER_A, op, RevokeOutcome::Confirmed),
        Err(Refusal::Replay)
    );
    assert!(rt
        .incident_report(MONITOR)
        .unwrap()
        .iter()
        .all(|i| i.provider != ProviderStatus::Confirmed));
    // Past the provider expiry the exposure has ended, and says so.
    e.advance(700);
    let inc = rt.incident_report(MONITOR).unwrap();
    assert_eq!(inc[0].provider, ProviderStatus::Expired);
    assert_eq!(inc[0].provider_expires_at, Some(1_600));
}

#[path = "rotation_overlap_tests.rs"]
mod overlap;
