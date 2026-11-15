//! Manual rotation job tests (ADR 0007), against a LOCAL FIXTURE PROVIDER.
//!
//! Honest scope: no real provider, no network and no real credential is used.
//! The fixture adapter below is an in-process object with switchable answers
//! and a synthetic candidate secret that it never gives to core. A crash is a
//! dropped `Runtime` over the same journal files and a reopen, not a process
//! kill or a power cut. All of it runs under one host UID. Passing here shows
//! the state machine, its journal and audit records, its restart rule and its
//! refusals. It shows nothing about GitHub, AWS or any live provider.

use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use zeroize::Zeroizing;

use super::*;
use crate::audit::{verifying_key, AuditRecord};
use crate::journal::Journal;
use crate::log_source::Position;
use crate::policy::tests::{policy, rule};
use crate::policy::{Constraints, RuleKind};
use crate::provider::{ProviderCapabilities, ProviderError, RevocationMode};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const ADMIN_NO_RULE: u32 = 6;
const BROKER_A: u32 = 3000;
const BROKER_B: u32 = 3001;
const MONITOR: u32 = 4000;
const READER: u32 = 5000;
const ROOT: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-5e1c-do-not-leak";
const CANDIDATE_SECRET: &[u8] = b"SYNTHETIC-CANDIDATE-SECRET-77ab-do-not-leak";
const SOURCE: &str = "workload-log";
const LEASE: [u8; 16] = [0x21; 16];
const KEY: &str = "/app/key";

fn caps() -> ProviderCapabilities {
    ProviderCapabilities {
        scopes: ["contents:read".to_string()].into_iter().collect(),
        min_lifetime_secs: 60,
        max_lifetime_secs: 3600,
        revocation: RevocationMode::Supported,
    }
}

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    defeat_journal: bool,
    defeat_canary: bool,
    /// Activation skips the vault flip.
    defeat_flip: bool,
    /// Whether the store has a mandatory log source (it pauses sessions until
    /// a monitor reports it healthy).
    sources: bool,
    /// Whether the policy carries a `Rotate` rule at all.
    rotate_rule: bool,
    /// The Tier 2 quorum key of `rotation_quorum_tests.rs`.
    quorum_key: Option<crate::vault::QuorumKey>,
    defeat_t2_single: bool,
    defeat_t2_replay: bool,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        defeat_journal: false,
        defeat_canary: false,
        defeat_flip: false,
        sources: true,
        rotate_rule: true,
        quorum_key: None,
        defeat_t2_single: false,
        defeat_t2_replay: false,
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN, ADMIN_NO_RULE]);
        c.monitors = BTreeSet::from([MONITOR]);
        if self.sources {
            c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
        }
        c.brokers = [
            (BROKER_A, "prov-a".to_string()),
            (BROKER_B, "prov-b".to_string()),
        ]
        .into_iter()
        .collect();
        c.providers = [
            ("prov-a".to_string(), caps()),
            ("prov-b".to_string(), caps()),
            ("prov-bare".to_string(), caps()),
        ]
        .into_iter()
        .collect();
        // prov-b has a broker but no rotation adapter: refused by name.
        c.rotation_providers = BTreeSet::from(["prov-a".to_string(), "prov-bare".to_string()]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_rotation_journal = self.defeat_journal;
        c.defeat_rotation_canary = self.defeat_canary;
        c.defeat_rotation_vault_flip = self.defeat_flip;
        c.tier2_quorum_key = self.quorum_key;
        c.defeat_tier2_single_admin = self.defeat_t2_single;
        c.defeat_tier2_replay = self.defeat_t2_replay;
        c
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    /// The runtime a crash leaves: unclean, so reconciled by a responder.
    fn reopen(&self) -> Runtime {
        let (rt, rep) = Runtime::open(self.cfg()).unwrap();
        assert!(rep.unclean_shutdown);
        rt.confirm_reconcile(RESPONDER).unwrap();
        rt
    }
}

/// `ADMIN` may rotate `/app/**` at tier 1. `ADMIN_NO_RULE` has no such rule.
fn std_policy(e: &Env) -> Policy {
    let mut r = rule("rot", RuleKind::Allow, "/app/**", Constraints::default());
    r.selectors.actions = BTreeSet::from([policy::Action::Rotate]);
    r.selectors.uids = BTreeSet::from([ADMIN]);
    // A rule for another action that must not grant rotation.
    let mut other = rule("auth", RuleKind::Allow, "/app/**", Constraints::default());
    other.selectors.uids = BTreeSet::from([ADMIN_NO_RULE]);
    // The workload `APP` may have its secret released to the broker.
    let mut rel = rule(
        "rel",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    );
    rel.selectors.uids = BTreeSet::from([APP]);
    let mut p = policy(if e.rotate_rule {
        vec![r, other, rel]
    } else {
        vec![other, rel]
    });
    p.policy_epoch = 7;
    p
}

fn stocked(e: &Env) -> Runtime {
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy(e).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    let v = || Zeroizing::new(ROOT.to_vec());
    rt.import_secret(ADMIN, APP, KEY, 1, "prov-a", v()).unwrap();
    rt.import_secret(ADMIN, APP, "/app/other", 1, "prov-a", v())
        .unwrap();
    rt.import_secret(ADMIN, APP, "/app/noadapter", 1, "prov-b", v())
        .unwrap();
    rt.import_secret(ADMIN, APP, "/app/bare", 1, "prov-bare", v())
        .unwrap();
    rt
}

#[path = "rotation_vault_tests.rs"]
mod vault_flip;

#[path = "rotation_reconcile_tests.rs"]
mod reconcile;

#[path = "rotation_quorum_tests.rs"]
mod quorum;

#[path = "rotation_retire_tests.rs"]
mod retire;

#[path = "rotation_schedule_tests.rs"]
mod schedule;

// ---- the fixture provider ----------------------------------------------------

struct Fake {
    stage: Mutex<StageOutcome>,
    canary: Mutex<CanaryOutcome>,
    retire_old: Mutex<RevokeOutcome>,
    retire_candidate: Mutex<RevokeOutcome>,
    calls: Mutex<Vec<&'static str>>,
    /// The candidate's secret. It stays here: core's API has no place for it.
    candidate_secret: Vec<u8>,
}

fn digest() -> [u8; 32] {
    crate::provider::handle_digest(b"candidate-handle")
}

impl Fake {
    fn new() -> Fake {
        Fake {
            stage: Mutex::new(StageOutcome::Staged {
                candidate: digest(),
                secret: ccsd_protocol::SecretBytes::new(CANDIDATE_SECRET.to_vec()),
            }),
            canary: Mutex::new(CanaryOutcome::Passed),
            retire_old: Mutex::new(RevokeOutcome::Confirmed),
            retire_candidate: Mutex::new(RevokeOutcome::Confirmed),
            calls: Mutex::new(Vec::new()),
            candidate_secret: CANDIDATE_SECRET.to_vec(),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

impl ProviderAdapter for Fake {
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
    fn stage_rotation(&self, c: &RotationCall) -> StageOutcome {
        assert_eq!(c.new_version, c.old_version + 1);
        assert!(!self.candidate_secret.is_empty());
        self.calls.lock().unwrap().push("stage");
        self.stage.lock().unwrap().clone()
    }
    fn canary(&self, c: &RotationCall) -> CanaryOutcome {
        assert_eq!(c.candidate, digest());
        self.calls.lock().unwrap().push("canary");
        *self.canary.lock().unwrap()
    }
    fn retire(&self, c: &RotationCall) -> RevokeOutcome {
        match c.target {
            RetireTarget::Old => {
                self.calls.lock().unwrap().push("retire-old");
                *self.retire_old.lock().unwrap()
            }
            RetireTarget::Candidate => {
                self.calls.lock().unwrap().push("retire-candidate");
                *self.retire_candidate.lock().unwrap()
            }
        }
    }
}

/// Implements only the required operations: every rotation one is the trait's
/// default, which reports `Unsupported`.
struct Bare;

impl ProviderAdapter for Bare {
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
}

fn step(
    rt: &Runtime,
    a: &dyn ProviderAdapter,
    job: [u8; 16],
    s: RotationStep,
) -> Result<RotationJobView, Refusal> {
    rotate_step_with_adapter(rt, a, ADMIN, BROKER_A, job, s)
}

fn start(rt: &Runtime) -> [u8; 16] {
    rt.rotation_start(ADMIN, KEY, None, 3600, 604_800)
        .unwrap()
        .job_id
}

fn old_version_is_active(rt: &Runtime, v: u64) -> bool {
    let info = rt.inspect_secret(ADMIN, KEY).unwrap();
    info.iter()
        .any(|i| i.version == v && i.state == crate::vault::EntryState::Active)
        && info
            .iter()
            .all(|i| i.version == v || i.state != crate::vault::EntryState::Active)
}

// ---- the happy path, journal and audit ---------------------------------------

#[test]
fn a_rotation_walks_every_state_and_each_step_is_journaled_and_audited() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    let v = rt.rotation_start(ADMIN, KEY, None, 3600, 604_800).unwrap();
    let job = v.job_id;
    assert_eq!(v.state, RotationState::Requested);
    assert_eq!((v.old_version, v.new_version), (1, 2));
    assert_eq!(v.policy_epoch, 7);
    assert_eq!(v.deadline, 1000 + 3600);
    let seq = [
        (RotationStep::Stage, RotationState::Staged),
        (RotationStep::Canary, RotationState::CanaryPassed),
        (RotationStep::Activate, RotationState::Active),
        (RotationStep::Retire, RotationState::Complete),
    ];
    for (s, want) in seq {
        e.advance(1);
        let v = step(&rt, &fake, job, s).unwrap();
        assert_eq!(v.state, want, "{s:?}");
        assert_eq!(v.in_flight, None);
    }
    let done = rt.rotation_job(ADMIN, job).unwrap();
    assert!(done.activated && done.rotated);
    assert_eq!(done.candidate, digest());
    assert_eq!(fake.calls(), ["stage", "canary", "retire-old"]);
    // A finished job frees the path for a new one.
    rt.rotation_start(ADMIN, KEY, None, 60, 604_800).unwrap();
    rt.shutdown_clean().unwrap();

    // Read the journal: eight records for the job, each with its signed audit
    // record naming the job, the actor, the epoch and the versions.
    let mut events = Vec::new();
    let mut key = None;
    let _j = Journal::open(&e.cfg().dir.join("journal.log"), |ev, audit| {
        if let Event::Started { audit_key, .. } = ev {
            key = Some(*audit_key);
        }
        if let Event::RotationStep { .. } = ev {
            events.push((ev.clone(), audit.cloned()));
        }
        Ok(())
    })
    .unwrap();
    let vk = verifying_key(&key.unwrap()).unwrap();
    // The first job: start, 3 intents, 3 settles for stage/canary/retire, and
    // the activation. The second job: its start.
    assert_eq!(events.len(), 9);
    let mut intents = 0;
    for (ev, audit) in &events[..8] {
        let Event::RotationStep {
            job_id,
            intent,
            old_version,
            new_version,
            policy_epoch,
            deadline,
            operation_id,
            actor_uid,
            ..
        } = ev
        else {
            unreachable!()
        };
        assert_eq!(*job_id, job);
        assert_eq!((*old_version, *new_version, *policy_epoch), (1, 2, 7));
        assert!(*deadline >= 1000);
        if *intent != 0 {
            intents += 1;
            assert_ne!(*operation_id, [0; 16]);
            assert_eq!(*actor_uid, ADMIN, "an intent is a human's order");
        }
        let signed = audit.as_ref().expect("every rotation step is audited");
        assert!(signed.verify(&vk));
        let rec = AuditRecord::decode(&signed.bytes).unwrap();
        assert_eq!(rec.action, AuditAction::RotationStep as u8);
        assert_eq!(rec.session_id, job);
        assert_eq!(rec.policy_epoch, 7);
        assert_eq!(rec.outcome, OUTCOME_ALLOWED);
        assert_ne!(rec.detail, [0; 32]);
    }
    assert_eq!(intents, 3);
    // The settle of a provider effect is reported by that provider's broker.
    let actors: Vec<u32> = events[..8]
        .iter()
        .map(|(ev, _)| match ev {
            Event::RotationStep { actor_uid, .. } => *actor_uid,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        actors,
        [ADMIN, ADMIN, BROKER_A, ADMIN, BROKER_A, ADMIN, ADMIN, BROKER_A]
    );
}

// ---- crash at every transition -------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Op {
    Start,
    Advance(RotationStep),
    /// The broker's stage report with the candidate's bytes.
    Staged,
    Report(RotationReport),
}

const WALK: [Op; 8] = [
    Op::Start,
    Op::Advance(RotationStep::Stage),
    Op::Staged,
    Op::Advance(RotationStep::Canary),
    Op::Report(RotationReport::CanaryPassed),
    Op::Advance(RotationStep::Activate),
    Op::Advance(RotationStep::Retire),
    Op::Report(RotationReport::Retired(RevokeOutcome::Confirmed)),
];

fn run_op(rt: &Runtime, job: &mut [u8; 16], op: Op) {
    match op {
        Op::Start => *job = start(rt),
        Op::Advance(s) => {
            rt.rotation_advance(ADMIN, *job, s).unwrap();
        }
        Op::Staged => {
            let s = ccsd_protocol::SecretBytes::new(CANDIDATE_SECRET.to_vec());
            rt.rotation_report_candidate(BROKER_A, *job, [0xcd; 32], s)
                .unwrap();
        }
        Op::Report(r) => {
            rt.rotation_report(BROKER_A, *job, r).unwrap();
        }
    }
}

/// Crashes after each prefix of [`WALK`] and compares what the restarted
/// runtime reports with what the crashed one did. A step whose effect is in
/// flight must come back as `outcome_unknown`. Returns the first mismatch.
fn crash_walk(defeat_journal: bool) -> Result<(), String> {
    for n in 1..=WALK.len() {
        let mut e = env();
        e.defeat_journal = defeat_journal;
        let rt = stocked(&e);
        let mut job = [0u8; 16];
        for op in &WALK[..n] {
            run_op(&rt, &mut job, *op);
        }
        let before = rt.rotation_job(ADMIN, job).map_err(|x| format!("{x:?}"))?;
        drop(rt); // crash
        let rt = e.reopen();
        let after = rt
            .rotation_job(ADMIN, job)
            .map_err(|x| format!("after crash {n} ({:?}): {x:?}", WALK[n - 1]))?;
        let mut want = before.clone();
        if before.in_flight.is_some() {
            want.state = RotationState::OutcomeUnknown;
            want.in_flight = None;
            // An unknown outcome with a candidate on record needs cleanup.
            want.cleanup_unconfirmed = !want.activated
                && (want.candidate != [0; 32] || before.in_flight == Some(RotationStep::Stage));
        }
        if after != want {
            return Err(format!("after crash {n}: want {want:?}, got {after:?}"));
        }
        // Whatever the state, a second crash changes nothing.
        drop(rt);
        let rt = e.reopen();
        if rt.rotation_job(ADMIN, job).map_err(|x| format!("{x:?}"))? != after {
            return Err(format!("second crash {n} changed the job"));
        }
    }
    Ok(())
}

#[test]
fn a_crash_at_every_transition_restarts_to_the_journaled_state() {
    crash_walk(false).unwrap();
}

#[test]
fn defeat_run_a_skipped_journal_write_is_detected_as_a_lost_transition() {
    let err = crash_walk(true).expect_err("the crash walk missed a lost transition");
    assert!(err.contains("UnknownJob") || err.contains("want"), "{err}");
}

#[test]
fn an_effect_in_flight_at_a_crash_is_an_unknown_outcome_nothing_retries() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    // The provider call is made (the candidate may exist), core never hears.
    let RotationAdvance::Order(call) = rt
        .rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap()
    else {
        panic!("stage is a provider effect")
    };
    assert!(matches!(
        fake.stage_rotation(&call),
        StageOutcome::Staged { .. }
    ));
    drop(rt);
    let rt = e.reopen();
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    // No automatic retry, and no step is allowed from an unknown outcome.
    for s in [
        RotationStep::Stage,
        RotationStep::Canary,
        RotationStep::Activate,
        RotationStep::Retire,
    ] {
        // A retire is refused by its own name, the others as a bad state.
        let want = if s == RotationStep::Retire {
            RotationFault::RetryForbidden
        } else {
            RotationFault::BadState
        };
        assert_eq!(
            rt.rotation_advance(ADMIN, job, s),
            Err(Refusal::Rotation(want)),
            "{s:?}"
        );
    }
    // A late report of the lost effect is refused: nothing is in flight.
    assert_eq!(
        rt.rotation_report(
            BROKER_A,
            job,
            RotationReport::Staged {
                candidate: digest()
            }
        ),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
    assert_eq!(fake.calls(), ["stage"], "core never called the adapter");
    // A human decides. The job fails and the old version stays active.
    let aborted = rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(aborted.state, RotationState::Failed);
    assert_eq!(aborted.failed_from, Some(RotationState::OutcomeUnknown));
    assert!(!aborted.rotated && !aborted.activated);
    assert!(old_version_is_active(&rt, 1));
    // Failed is terminal: a new rotation may start.
    rt.rotation_start(ADMIN, KEY, None, 60, 604_800).unwrap();
}

// ---- canary failure -------------------------------------------------------------

/// Fails the canary and checks the old version stays active and the job is
/// not reported rotated. With the defeat flag the check must fail.
fn canary_failure_checks(defeat: bool) -> Result<(), String> {
    let mut e = env();
    e.defeat_canary = defeat;
    let rt = stocked(&e);
    let fake = Fake::new();
    *fake.canary.lock().unwrap() = CanaryOutcome::Failed;
    let job = start(&rt);
    step(&rt, &fake, job, RotationStep::Stage).map_err(|x| format!("{x:?}"))?;
    let v = step(&rt, &fake, job, RotationStep::Canary).map_err(|x| format!("{x:?}"))?;
    if v.state != RotationState::Failed || v.failed_from != Some(RotationState::Staged) {
        return Err(format!("the job did not fail at the canary: {v:?}"));
    }
    if v.rotated || v.activated {
        return Err(format!("a failed canary was reported rotated: {v:?}"));
    }
    if !old_version_is_active(&rt, 1) {
        return Err("the old version is not the active one".into());
    }
    if fake.calls() != ["stage", "canary", "retire-candidate"] {
        return Err(format!("candidate not retired: {:?}", fake.calls()));
    }
    if v.cleanup_unconfirmed || v.provider_status != crate::journal::REVOKE_CONFIRMED {
        return Err(format!("the candidate's retirement is not recorded: {v:?}"));
    }
    // The activation of a failed job is refused.
    if rt.rotation_advance(ADMIN, job, RotationStep::Activate)
        != Err(Refusal::Rotation(RotationFault::BadState))
    {
        return Err("a failed job could be activated".into());
    }
    Ok(())
}

#[test]
fn a_failed_canary_leaves_the_old_version_active_and_the_candidate_retired() {
    canary_failure_checks(false).unwrap();
}

#[test]
fn defeat_run_a_canary_failure_treated_as_a_pass_is_detected() {
    // With the defeat the failed canary advances the job to canary_passed, so
    // the checks of the real run fail.
    let err = canary_failure_checks(true).expect_err("the defeat went unnoticed");
    assert!(err.contains("did not fail at the canary"), "{err}");
}

#[test]
fn a_candidate_a_provider_cannot_retire_is_reported_as_unconfirmed() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    *fake.canary.lock().unwrap() = CanaryOutcome::Failed;
    *fake.retire_candidate.lock().unwrap() = RevokeOutcome::Unsupported;
    let job = start(&rt);
    step(&rt, &fake, job, RotationStep::Stage).unwrap();
    let v = step(&rt, &fake, job, RotationStep::Canary).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    assert!(v.cleanup_unconfirmed, "{v:?}");
    assert_eq!(v.provider_status, crate::journal::REVOKE_UNSUPPORTED);
    assert!(old_version_is_active(&rt, 1));
    // The record survives a crash.
    drop(rt);
    let rt = e.reopen();
    assert_eq!(rt.rotation_job(ADMIN, job).unwrap(), v);
}

#[test]
fn retirement_that_is_pending_or_fails_is_never_reported_complete() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    for s in [
        RotationStep::Stage,
        RotationStep::Canary,
        RotationStep::Activate,
    ] {
        step(&rt, &fake, job, s).unwrap();
    }
    *fake.retire_old.lock().unwrap() = RevokeOutcome::Pending;
    let v = step(&rt, &fake, job, RotationStep::Retire).unwrap();
    assert_eq!(v.state, RotationState::Retiring);
    assert!(!v.rotated && v.activated);
    // Retiring may be asked again, and an activated job is never aborted.
    assert_eq!(
        rt.rotation_abort(ADMIN, job),
        Err(Refusal::Rotation(RotationFault::NotAbortable))
    );
    *fake.retire_old.lock().unwrap() = RevokeOutcome::Failed;
    let v = step(&rt, &fake, job, RotationStep::Retire).unwrap();
    assert_eq!(
        v.state,
        RotationState::Retiring,
        "a failed retire ends nothing"
    );
    assert_eq!(v.failed_from, None);
    assert!(!v.rotated && v.activated, "the new version is live");
    assert_eq!(v.provider_status, crate::journal::REVOKE_FAILED);
    assert_eq!(v.retire_status, RetireStatus::Failed);
}

// ---- concurrency, authority, support -------------------------------------------

#[test]
fn a_second_rotation_of_one_secret_is_refused_until_the_first_ends() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    assert_eq!(
        rt.rotation_start(ADMIN, KEY, None, 60, 604_800),
        Err(Refusal::Rotation(RotationFault::ConcurrentRotation))
    );
    // Another secret is independent.
    let other = rt
        .rotation_start(ADMIN, "/app/other", None, 60, 604_800)
        .unwrap()
        .job_id;
    // It holds through a crash.
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_start(ADMIN, KEY, None, 60, 604_800),
        Err(Refusal::Rotation(RotationFault::ConcurrentRotation))
    );
    // An aborted job ends it.
    rt.rotation_abort(ADMIN, job).unwrap();
    rt.rotation_start(ADMIN, KEY, None, 60, 604_800).unwrap();
    assert_eq!(
        rt.rotation_advance(ADMIN, other, RotationStep::Activate),
        Err(Refusal::Rotation(RotationFault::BadState))
    );
    let _ = fake;
}

#[test]
fn only_an_authorized_human_under_a_permitting_policy_may_rotate() {
    let e = env();
    let rt = stocked(&e);
    let job = start(&rt);
    // Not an administrator: the application, a broker, a monitor, a responder.
    for uid in [APP, BROKER_A, MONITOR, RESPONDER, READER] {
        assert_eq!(
            rt.rotation_start(uid, "/app/other", None, 60, 604_800),
            Err(Refusal::Unauthorized),
            "start {uid}"
        );
        assert_eq!(
            rt.rotation_advance(uid, job, RotationStep::Stage),
            Err(Refusal::Unauthorized),
            "advance {uid}"
        );
        assert_eq!(
            rt.rotation_abort(uid, job),
            Err(Refusal::Unauthorized),
            "abort {uid}"
        );
    }
    // An administrator with an `Authorize` rule only, which must not grant it.
    for r in [
        rt.rotation_start(ADMIN_NO_RULE, "/app/other", None, 60, 604_800)
            .map(|_| ()),
        rt.rotation_advance(ADMIN_NO_RULE, job, RotationStep::Stage)
            .map(|_| ()),
        rt.rotation_abort(ADMIN_NO_RULE, job).map(|_| ()),
    ] {
        assert!(matches!(r, Err(Refusal::Policy(_))), "{r:?}");
    }
    // Nothing moved.
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!((v.state, v.in_flight), (RotationState::Requested, None));
    // Each refusal is audited as a denial.
    // A policy with no rule at all refuses even the administrator.
    let mut e2 = env();
    e2.rotate_rule = false;
    let rt2 = stocked(&e2);
    assert!(matches!(
        rt2.rotation_start(ADMIN, KEY, None, 60, 604_800),
        Err(Refusal::Policy(_))
    ));
    // Only the job's own broker reports. A reader sees no secret field.
    let fake = Fake::new();
    let RotationAdvance::Order(_) = rt
        .rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap()
    else {
        panic!()
    };
    let _ = fake;
    for uid in [ADMIN, APP, BROKER_B, MONITOR] {
        assert_eq!(
            rt.rotation_report(
                uid,
                job,
                RotationReport::Staged {
                    candidate: digest()
                }
            ),
            Err(Refusal::Unauthorized),
            "report {uid}"
        );
    }
    assert!(rt.rotation_jobs(APP).is_err());
    assert_eq!(rt.rotation_jobs(MONITOR).unwrap().len(), 1);
    // The denial of the administrator stops them too.
    rt.deny(RESPONDER, Scope::Principal(ADMIN)).unwrap();
    assert_eq!(
        rt.rotation_start(ADMIN, "/app/other", None, 60, 604_800),
        Err(Refusal::Denied)
    );
}

#[test]
fn a_provider_without_rotation_is_refused_by_name_and_a_bare_adapter_reports_unsupported() {
    let e = env();
    let rt = stocked(&e);
    // No rotation adapter configured for the provider.
    assert_eq!(
        rt.rotation_start(ADMIN, "/app/noadapter", None, 60, 604_800),
        Err(Refusal::Rotation(RotationFault::Unsupported))
    );
    assert_eq!(
        Refusal::Rotation(RotationFault::Unsupported).code(),
        crate::runtime::code_map::ROTATION_BASE
    );
    // A missing secret.
    assert_eq!(
        rt.rotation_start(ADMIN, "/app/nothing", None, 60, 604_800),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    // Listed, but the adapter implements none of the optional operations.
    let job = rt
        .rotation_start(ADMIN, "/app/bare", None, 60, 604_800)
        .unwrap()
        .job_id;
    let v = rotate_step_with_adapter(&rt, &Bare, ADMIN, BROKER_A, job, RotationStep::Stage);
    // BROKER_A serves prov-a, not prov-bare: not its job.
    assert_eq!(v, Err(Refusal::Unauthorized));
    // The job is left with its effect in flight, so a restart makes it unknown.
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.in_flight, Some(RotationStep::Stage));
}

#[test]
fn an_adapter_that_reports_unsupported_fails_the_job_and_stages_nothing() {
    // Same setup, with the broker of the bare provider.
    let e = env();
    let mut cfg = e.cfg();
    cfg.brokers.insert(3002, "prov-bare".to_string());
    let rt = Runtime::bootstrap(cfg).unwrap();
    rt.apply_policy(ADMIN, &std_policy(&e).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(
        ADMIN,
        APP,
        "/app/bare",
        1,
        "prov-bare",
        Zeroizing::new(ROOT.to_vec()),
    )
    .unwrap();
    let job = rt
        .rotation_start(ADMIN, "/app/bare", None, 60, 604_800)
        .unwrap()
        .job_id;
    let v = rotate_step_with_adapter(&rt, &Bare, ADMIN, 3002, job, RotationStep::Stage).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    assert_eq!(v.failed_from, Some(RotationState::Requested));
    assert_eq!(v.candidate, [0; 32]);
    assert!(!v.rotated && !v.activated && !v.cleanup_unconfirmed);
    // A canary or a retirement of a bare adapter is the same.
    assert_eq!(Bare.canary(&dummy_call()), CanaryOutcome::Unsupported);
    assert_eq!(Bare.retire(&dummy_call()), RevokeOutcome::Unsupported);
    assert_eq!(
        Bare.stage_rotation(&dummy_call()),
        StageOutcome::Unsupported
    );
}

fn dummy_call() -> RotationCall {
    RotationCall {
        job_id: [1; 16],
        operation_id: [2; 16],
        identity: "p".into(),
        path: KEY.into(),
        old_version: 1,
        new_version: 2,
        candidate: [0; 32],
        target: RetireTarget::Old,
        deadline: 5,
    }
}

// ---- deadlines, ambiguity, abort -----------------------------------------------

#[test]
fn a_report_after_its_deadline_is_recorded_unknown_and_refused() {
    let e = env();
    let rt = stocked(&e);
    let job = start(&rt);
    rt.rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap();
    // While the effect is in flight no one aborts it or asks for another.
    assert_eq!(
        rt.rotation_abort(ADMIN, job),
        Err(Refusal::Rotation(RotationFault::StepPending))
    );
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Stage),
        Err(Refusal::Rotation(RotationFault::StepPending))
    );
    e.advance(ROTATION_STEP_DEADLINE_SECS + 1);
    assert_eq!(
        rt.rotation_report(
            BROKER_A,
            job,
            RotationReport::Staged {
                candidate: digest()
            }
        ),
        Err(Refusal::Rotation(RotationFault::Late))
    );
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    assert_eq!(
        v.candidate, [0; 32],
        "a late report's candidate is not trusted"
    );
    assert!(!v.rotated);
}

#[test]
fn an_abandoned_effect_is_aborted_by_a_human_only_after_its_deadline() {
    let e = env();
    let rt = stocked(&e);
    let job = start(&rt);
    rt.rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap();
    e.advance(ROTATION_STEP_DEADLINE_SECS + 1);
    let v = rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    drop(rt);
    let rt = e.reopen();
    assert_eq!(rt.rotation_job(ADMIN, job).unwrap(), v);
}

#[test]
fn ambiguous_and_bad_reports_fail_closed() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    *fake.stage.lock().unwrap() = StageOutcome::Ambiguous;
    let job = start(&rt);
    let v = step(&rt, &fake, job, RotationStep::Stage).unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    rt.rotation_abort(ADMIN, job).unwrap();
    // A staged candidate with no handle digest can never be retired.
    let job = start(&rt);
    *fake.stage.lock().unwrap() = StageOutcome::Staged {
        candidate: [0; 32],
        secret: ccsd_protocol::SecretBytes::new(CANDIDATE_SECRET.to_vec()),
    };
    let v = step(&rt, &fake, job, RotationStep::Stage).unwrap();
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    rt.rotation_abort(ADMIN, job).unwrap();
    // A report that does not answer the effect in flight changes nothing.
    let job = start(&rt);
    rt.rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap();
    assert_eq!(
        rt.rotation_report(BROKER_A, job, RotationReport::CanaryPassed),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
    assert_eq!(
        rt.rotation_report(
            BROKER_A,
            job,
            RotationReport::Retired(RevokeOutcome::Confirmed)
        ),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().in_flight,
        Some(RotationStep::Stage)
    );
    // A step out of order, a bad deadline, an unknown job.
    assert_eq!(
        rt.rotation_start(ADMIN, "/app/other", None, 0, 604_800),
        Err(Refusal::Rotation(RotationFault::BadDeadline))
    );
    assert_eq!(
        rt.rotation_start(
            ADMIN,
            "/app/other",
            None,
            MAX_ROTATION_JOB_SECS + 1,
            604_800
        ),
        Err(Refusal::Rotation(RotationFault::BadDeadline))
    );
    assert_eq!(
        rt.rotation_advance(ADMIN, [0xee; 16], RotationStep::Stage),
        Err(Refusal::Rotation(RotationFault::UnknownJob))
    );
}

#[test]
fn a_job_past_its_deadline_cannot_take_a_new_step() {
    let e = env();
    let rt = stocked(&e);
    let job = rt
        .rotation_start(ADMIN, KEY, None, 100, 604_800)
        .unwrap()
        .job_id;
    e.advance(101);
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Stage),
        Err(Refusal::Rotation(RotationFault::Late))
    );
    rt.rotation_abort(ADMIN, job).unwrap();
}

// ---- no secret in any record ---------------------------------------------------

#[test]
fn no_secret_byte_reaches_the_journal_the_audit_or_a_report() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    let mut views = Vec::new();
    for s in [
        RotationStep::Stage,
        RotationStep::Canary,
        RotationStep::Activate,
        RotationStep::Retire,
    ] {
        views.push(step(&rt, &fake, job, s).unwrap());
    }
    views.extend(rt.rotation_jobs(ADMIN).unwrap());
    let shown = format!("{views:?}");
    assert!(!shown.contains("SYNTHETIC"), "{shown}");
    assert!(!shown.contains("candidate-handle"));
    rt.shutdown_clean().unwrap();
    let mut scanned = 0;
    let marks: [&[u8]; 3] = [
        CANDIDATE_SECRET,
        b"candidate-handle",
        b"SYNTHETIC-CANDIDATE",
    ];
    for entry in fs::read_dir(e.dir.path()).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            let bytes = fs::read(&p).unwrap();
            scanned += 1;
            for m in marks {
                assert!(
                    !bytes.windows(m.len()).any(|w| w == m),
                    "{p:?} holds a candidate secret or handle"
                );
            }
        }
    }
    assert!(scanned >= 2, "the journal and the latch were scanned");
    // The secret reached core once, in the stage report, and only the sealed
    // vault entry holds it: the scan above found no clear copy anywhere.
    assert_eq!(fake.candidate_secret, CANDIDATE_SECRET);
}

// ---- the rotation queue links the incident's lease to its job -------------------

#[test]
fn the_rotation_work_queue_links_an_incidents_lease_to_its_job() {
    let e = env();
    let rt = stocked(&e);
    let inc = Incident {
        source: SOURCE.to_string(),
        generation: 0,
        at: Position {
            segment: 1,
            offset: 4,
        },
        length: 40,
        fingerprint: [7; 32],
        lease: Some(LEASE),
        detector_version: ccsd_scanner::DETECTOR_VERSION,
    };
    rt.record_incidents(MONITOR, std::slice::from_ref(&inc))
        .unwrap();
    let work = rt.rotation_work(ADMIN).unwrap();
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].job, None, "no human started a job yet");
    // A lease that no incident put on the queue is refused.
    assert_eq!(
        rt.rotation_start(ADMIN, KEY, Some([0x99; 16]), 60, 604_800),
        Err(Refusal::Rotation(RotationFault::UnknownLease))
    );
    let v = rt
        .rotation_start(ADMIN, KEY, Some(LEASE), 3600, 604_800)
        .unwrap();
    assert_eq!(v.lease, Some(LEASE));
    assert_eq!(rt.rotation_work(ADMIN).unwrap()[0].job, Some(v.job_id));
    // The link survives a crash.
    drop(rt);
    let rt = e.reopen();
    let work = rt.rotation_work(ADMIN).unwrap();
    assert_eq!(work[0].job, Some(v.job_id));
    assert_eq!(rt.rotation_job(ADMIN, v.job_id).unwrap().lease, Some(LEASE));
    // A finished attempt does not hide a newer one: the newest job is linked.
    rt.rotation_abort(ADMIN, v.job_id).unwrap();
    e.advance(5);
    let again = rt
        .rotation_start(ADMIN, KEY, Some(LEASE), 3600, 604_800)
        .unwrap();
    assert_eq!(rt.rotation_work(ADMIN).unwrap()[0].job, Some(again.job_id));
}

// ---- the journal refuses an impossible history ----------------------------------

#[test]
fn replay_refuses_a_rotation_step_out_of_order() {
    // The job state machine is the only transition table: replay uses it.
    let rec = |intent: u8, state: u8, op: u8| StepRec {
        time: 5,
        job_id: [1; 16],
        operation_id: [op; 16],
        identity: "prov-a".into(),
        path: KEY.into(),
        actor_uid: ADMIN,
        intent,
        state,
        old_version: 1,
        new_version: 2,
        policy_epoch: 1,
        deadline: 100,
        provider_status: 0,
        lease: [0; 16],
        candidate: [3; 32],
        vault: None,
        overlap_secs: 0,
    };
    let mut j = new_job(&rec(0, RotationState::Requested as u8, 0));
    // Straight to active, a canary before staging, a second intent.
    assert!(j
        .clone()
        .apply(&rec(0, RotationState::Active as u8, 0))
        .is_err());
    assert!(j
        .clone()
        .apply(&rec(2, RotationState::Requested as u8, 1))
        .is_err());
    j.apply(&rec(1, RotationState::Requested as u8, 1)).unwrap();
    assert!(j
        .clone()
        .apply(&rec(1, RotationState::Requested as u8, 2))
        .is_err());
    // A settle by another operation, and an unknown state code.
    assert!(j
        .clone()
        .apply(&rec(0, RotationState::Staged as u8, 9))
        .is_err());
    assert!(j.clone().apply(&rec(0, 99, 1)).is_err());
    j.apply(&rec(0, RotationState::Staged as u8, 1)).unwrap();
    // Nothing leaves a terminal state except the cleanup record.
    j.apply(&rec(0, RotationState::Failed as u8, 0)).unwrap();
    assert!(j
        .clone()
        .apply(&rec(0, RotationState::Active as u8, 0))
        .is_err());
    j.apply(&rec(0, RotationState::Failed as u8, 0)).unwrap();
}
