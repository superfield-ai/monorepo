//! The runtime's use of the receipt library (ADR 0024): records for the
//! shipper, receipts and acknowledgements, the grant and proxy-use gates, and
//! the audited alert and denial. Time is an injected clock.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::receipt_ops::REJECTION_AUDIT_BURST;
use super::*;
use crate::audit::OUTCOME_ALLOWED_DEVELOPMENT_RESET;
use crate::platform::Profile;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::receipt::{Health, PinnedKey, Receipt, ReceiptIssuer, Rejection, SignedReceipt, Trust};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const SHIPPER: u32 = 3;
const KEY_ID: [u8; 16] = [4; 16];

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    issuer: ReceiptIssuer,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        issuer: ReceiptIssuer::from_seed(&[5; 32], KEY_ID).unwrap(),
    }
}

impl Env {
    fn cfg(&self, trust: Trust, profile: Profile) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.admins = BTreeSet::from([ADMIN]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.receipts = Some(ReceiptSetup {
            pinned: vec![PinnedKey {
                key_id: KEY_ID,
                public_key: self.issuer.public_key(),
            }],
            trust,
            profile,
            shippers: BTreeSet::from([SHIPPER]),
            verifiers: BTreeSet::new(),
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_trust_unsigned_ack: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_skip_hash_match: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_keep_pins: Vec::new(),
        });
        c
    }

    fn rt(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg(Trust::Receipts, Profile::Development)).unwrap();
        rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
        rt
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    /// The audit records the journal holds: action and outcome.
    fn records(&self) -> Vec<(u8, u16)> {
        let mut out = Vec::new();
        crate::journal::replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                out.push((r.action, r.outcome));
            }
            Ok(())
        })
        .unwrap();
        out
    }

    /// A receipt for `seq` of the batch, signed by the pinned issuer.
    fn receipt(&self, b: &AuditBatch, seq: u64) -> SignedReceipt {
        let rec = &b.records[(seq - b.records[0].record_seq()) as usize];
        self.issuer.sign(Receipt {
            store_id: b.store_id,
            store_incarnation: b.incarnation,
            stream_epoch: b.epoch,
            sequence: seq,
            record_hash: rec.hash(),
            retained_at: self.now(),
            receipt_key_id: KEY_ID,
        })
    }
}

trait Seq {
    fn record_seq(&self) -> u64;
}

impl Seq for SignedAudit {
    fn record_seq(&self) -> u64 {
        AuditRecord::decode(&self.bytes).unwrap().sequence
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

fn pull(rt: &Runtime) -> AuditBatch {
    rt.audit_pull(SHIPPER, 0, 256).unwrap()
}

fn submit(rt: &Runtime, s: &SignedReceipt) -> Result<u64, Refusal> {
    rt.submit_receipt(SHIPPER, &s.bytes, s.signature)
}

#[test]
fn a_shipper_pulls_core_s_records_and_a_signed_receipt_advances_the_sequence() {
    let e = env();
    let rt = e.rt();
    let _ = rt.prepare_session(APP, ids(1), req()).unwrap();
    let b = pull(&rt);
    assert_eq!(b.records.len() as u64, b.head);
    assert_eq!((b.store_id, b.incarnation, b.epoch), (STORE, 1, 1));
    assert_eq!(b.acknowledged, 0);
    assert!(b.head >= 2, "policy apply and session prepare are audited");
    let s = e.receipt(&b, b.head);
    assert_eq!(submit(&rt, &s), Ok(b.head));
    // Acknowledged records are no longer kept: the next pull is empty.
    let again = pull(&rt);
    assert!(again.records.is_empty() || again.records[0].record_seq() > b.head);
    assert_eq!(again.acknowledged, b.head);
    let st = rt.audit_status(ADMIN).unwrap();
    assert_eq!((st.acknowledged, st.trust), (b.head, Trust::Receipts));
}

#[test]
fn only_the_shipper_uid_reads_records_and_submits() {
    let e = env();
    let rt = e.rt();
    assert_eq!(rt.audit_pull(APP, 0, 8).unwrap_err(), Refusal::Unauthorized);
    assert_eq!(
        rt.audit_pull(ADMIN, 0, 8).unwrap_err(),
        Refusal::Unauthorized
    );
    let b = pull(&rt);
    let s = e.receipt(&b, b.head);
    assert_eq!(
        rt.submit_receipt(APP, &s.bytes, s.signature).unwrap_err(),
        Refusal::Unauthorized
    );
    assert_eq!(rt.shipper_ack(APP, 1).unwrap_err(), Refusal::Unauthorized);
    assert_eq!(rt.audit_status(APP).unwrap_err(), Refusal::Unauthorized);
    assert!(rt.audit_status(ADMIN).is_ok() && rt.audit_status(SHIPPER).is_ok());
}

#[test]
fn a_forged_receipt_and_a_shippers_own_ack_do_not_advance_and_are_audited() {
    let e = env();
    let rt = e.rt();
    let b = pull(&rt);
    let mut forged = e.receipt(&b, b.head);
    forged.signature = [0; 64];
    assert_eq!(
        submit(&rt, &forged),
        Err(Refusal::Receipt(Rejection::BadSignature))
    );
    // A receipt for another record's hash.
    let mut wrong = e.receipt(&b, b.head);
    wrong = e.issuer.sign(Receipt {
        record_hash: [0xee; 32],
        ..Receipt::decode(&wrong.bytes).unwrap()
    });
    assert_eq!(
        submit(&rt, &wrong),
        Err(Refusal::Receipt(Rejection::HashMismatch))
    );
    assert_eq!(
        rt.shipper_ack(SHIPPER, b.head),
        Err(Refusal::Receipt(Rejection::ShipperAckNotTrusted))
    );
    assert_eq!(rt.audit_status(SHIPPER).unwrap().acknowledged, 0);
    let rejected: Vec<u16> = e
        .records()
        .into_iter()
        .filter(|(a, _)| *a == AuditAction::ReceiptRejected as u8)
        .map(|(_, o)| o)
        .collect();
    assert_eq!(
        rejected,
        [
            Rejection::BadSignature.outcome(),
            Rejection::HashMismatch.outcome(),
            Rejection::ShipperAckNotTrusted.outcome()
        ]
    );
}

#[test]
fn the_audit_records_of_a_rejection_flood_are_bounded() {
    let e = env();
    let rt = e.rt();
    let b = pull(&rt);
    let mut bad = e.receipt(&b, b.head);
    bad.signature = [1; 64];
    for _ in 0..(REJECTION_AUDIT_BURST + 20) {
        let _ = submit(&rt, &bad);
    }
    let n = e
        .records()
        .iter()
        .filter(|(a, _)| *a == AuditAction::ReceiptRejected as u8)
        .count();
    assert_eq!(n as u32, REJECTION_AUDIT_BURST);
}

#[test]
fn sixty_seconds_without_a_receipt_refuses_grants_and_a_receipt_lifts_it() {
    let e = env();
    let rt = e.rt();
    // Records exist and none is acknowledged.
    let b = pull(&rt);
    assert!(b.head > 0);
    e.advance(59);
    assert!(rt.prepare_session(APP, ids(1), req()).is_ok());
    e.advance(2);
    assert_eq!(
        rt.prepare_session(APP, ids(2), req()).unwrap_err(),
        Refusal::AuditDeadline
    );
    assert_eq!(Refusal::AuditDeadline.code(), 22);
    // A session that is bound before the deadline cannot be used after it.
    let b = pull(&rt);
    let s = e.receipt(&b, b.head);
    assert_eq!(submit(&rt, &s), Ok(b.head));
    assert!(rt.prepare_session(APP, ids(3), req()).is_ok());
}

#[test]
fn use_and_bind_are_refused_after_the_deadline_too() {
    let e = env();
    let rt = e.rt();
    let id = rt.prepare_session(APP, ids(1), req()).unwrap();
    let ev = Evidence {
        incarnation_id: [101; 16],
        nonce: [51; 16],
        service_id: [1; 16],
        digest: [8; 32],
        observed_at: e.now() + 70,
    };
    e.advance(70);
    assert_eq!(
        rt.bind_session(APP, id, ev).unwrap_err(),
        Refusal::AuditDeadline
    );
    let live = Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now(),
    };
    assert_eq!(
        rt.authorize_use(APP, id, live).unwrap_err(),
        Refusal::AuditDeadline
    );
}

#[test]
fn the_alert_and_the_denial_are_each_audited_once() {
    let e = env();
    let rt = e.rt();
    let count = |action: AuditAction| {
        e.records()
            .into_iter()
            .filter(|(a, _)| *a == action as u8)
            .collect::<Vec<_>>()
    };
    rt.receipt_tick().unwrap();
    assert!(count(AuditAction::ReceiptAlert).is_empty());
    e.advance(10);
    rt.receipt_tick().unwrap();
    rt.receipt_tick().unwrap();
    assert_eq!(count(AuditAction::ReceiptAlert), [(54, OUTCOME_ALLOWED)]);
    e.advance(50);
    rt.receipt_tick().unwrap();
    rt.receipt_tick().unwrap();
    assert_eq!(
        count(AuditAction::ReceiptAlert),
        [(54, OUTCOME_ALLOWED), (54, OUTCOME_DENIED_BASE + 22)]
    );
    assert_eq!(rt.audit_status(ADMIN).unwrap().health, Health::Deny);
}

#[test]
fn no_receipt_setup_means_no_shipping_and_no_gate() {
    let e = env();
    let mut c = e.cfg(Trust::Receipts, Profile::Development);
    c.receipts = None;
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    e.advance(10_000);
    assert!(rt.prepare_session(APP, ids(1), req()).is_ok());
    assert!(!rt.ships_audit());
    assert_eq!(
        rt.audit_pull(SHIPPER, 0, 8).unwrap_err(),
        Refusal::Unauthorized
    );
}

#[test]
fn the_development_trust_takes_the_shippers_ack_and_declares_itself() {
    let e = env();
    let rt = Runtime::bootstrap(e.cfg(Trust::DevelopmentShipperAck, Profile::Development)).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    // The declaration is the first audit record.
    assert_eq!(
        e.records()[0],
        (
            AuditAction::ReceiptTrust as u8,
            OUTCOME_ALLOWED_DEVELOPMENT_RESET
        )
    );
    let b = pull(&rt);
    assert_eq!(rt.shipper_ack(SHIPPER, b.head), Ok(b.head));
    let st = rt.audit_status(SHIPPER).unwrap();
    assert_eq!(st.trust, Trust::DevelopmentShipperAck);
    assert_eq!(st.acknowledged, b.head);
}

#[test]
fn the_hardened_profile_refuses_the_development_trust_at_start() {
    let e = env();
    let r = Runtime::bootstrap(e.cfg(Trust::DevelopmentShipperAck, Profile::Hardened));
    assert!(matches!(r, Err(Refusal::Unavailable)));
}

#[test]
fn a_restart_is_a_new_epoch_and_a_new_stream() {
    let e = env();
    let rt = e.rt();
    let b = pull(&rt);
    drop(rt);
    let (rt, _) = Runtime::open(e.cfg(Trust::Receipts, Profile::Development)).unwrap();
    let b2 = pull(&rt);
    assert_eq!(b2.epoch, b.epoch + 1);
    assert_eq!(b2.acknowledged, 0);
    // A receipt of the old epoch is refused: wrong stream epoch.
    let old = e.receipt(&b, b.head);
    assert_eq!(
        submit(&rt, &old),
        Err(Refusal::Receipt(Rejection::WrongEpoch))
    );
}

#[test]
fn a_pull_resumes_from_the_acknowledged_sequence_whatever_after_says() {
    let e = env();
    let rt = e.rt();
    for n in 1..=3u8 {
        let _ = rt.prepare_session(APP, ids(n), req());
    }
    let b = pull(&rt);
    let mid = b.records[1].record_seq();
    let s = e.receipt(&b, mid);
    assert_eq!(submit(&rt, &s), Ok(mid));
    let rest = rt.audit_pull(SHIPPER, 0, 256).unwrap();
    assert_eq!(rest.records[0].record_seq(), mid + 1);
    assert_eq!(rest.records.len() as u64, rest.head - mid);
    let some = rt.audit_pull(SHIPPER, mid + 1, 256).unwrap();
    assert_eq!(some.records[0].record_seq(), mid + 2);
}

#[cfg(feature = "test-defeat-receipt-trust")]
#[test]
fn defeat_run_with_the_switch_a_lying_shipper_advances_and_the_deadline_never_fires() {
    let e = env();
    let mut c = e.cfg(Trust::Receipts, Profile::Development);
    c.receipts.as_mut().unwrap().defeat_trust_unsigned_ack = true;
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    let b = pull(&rt);
    // The shipper's word alone advances, though nothing was retained.
    assert_eq!(rt.shipper_ack(SHIPPER, b.head), Ok(b.head));
    // The advance is itself an audit record. The lie covers that one too.
    let again = pull(&rt);
    assert_eq!(rt.shipper_ack(SHIPPER, again.head), Ok(again.head));
    e.advance(500);
    assert!(rt.prepare_session(APP, ids(1), req()).is_ok());
}

const BROKER: u32 = 7;

/// Every runtime operation that grants authority or releases a secret, called
/// with arguments no check past the gate would accept. Each answer is the
/// refusal, or `None` if the call went through.
fn gated_calls(rt: &Runtime, id: [u8; 16], now: u64) -> Vec<(&'static str, Option<Refusal>)> {
    let live = Liveness {
        incarnation_id: [101; 16],
        observed_at: now,
    };
    let seen = Presence {
        incarnation_id: [101; 16],
        service_id: [1; 16],
        digest: [8; 32],
        observed_at: now,
    };
    let breq = || custody::BrokerRequest {
        path: "/app/x".into(),
        destination: None,
        scopes: BTreeSet::new(),
    };
    let mreq = || provider_ops::MintRequest {
        path: "/app/x".into(),
        scopes: BTreeSet::new(),
        destination: None,
        upstream_lifetime_secs: 60,
    };
    vec![
        ("prepare", rt.prepare_session(APP, ids(9), req()).err()),
        ("renew", rt.renew_session(APP, id, seen).err()),
        ("use", rt.authorize_use(APP, id, live.clone()).err()),
        (
            "secret release",
            rt.release_static_secret(APP, "/app/x").err(),
        ),
        (
            "secret release to env",
            rt.release_static_secret_env(APP, id, "X", "/app/x").err(),
        ),
        (
            "password hash release",
            rt.release_password_hash(APP, "/app/x").err(),
        ),
        (
            "scram verifier release",
            rt.release_scram_verifier(APP, "/app/x").err(),
        ),
        (
            "scram verifier release to env",
            rt.release_scram_verifier_env(APP, id, "X", "/app/x").err(),
        ),
        (
            "broker release",
            rt.release_to_broker(BROKER, id, breq(), live.clone()).err(),
        ),
        (
            "provider mint",
            rt.begin_mint(BROKER, id, mreq(), live).err(),
        ),
        ("app jwt", rt.sign_app_jwt(BROKER, "/app/k", b"a.b").err()),
        (
            "key signing and typed signing",
            rt.audit_gate_for(APP, AuditAction::KeySign).err(),
        ),
    ]
}

#[test]
fn every_authority_operation_is_refused_after_the_deadline_and_resumes_after_a_receipt() {
    let e = env();
    let mut cfg = e.cfg(Trust::Receipts, Profile::Development);
    cfg.brokers.insert(BROKER, "github".into());
    let rt = Runtime::bootstrap(cfg).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    // A bound session, made before the deadline.
    let id = rt.prepare_session(APP, ids(1), req()).unwrap();
    let ev = Evidence {
        incarnation_id: [101; 16],
        nonce: [51; 16],
        service_id: [1; 16],
        digest: [8; 32],
        observed_at: e.now(),
    };
    rt.bind_session(APP, id, ev).unwrap();
    // Within the deadline nothing is refused with the deadline code.
    e.advance(30);
    for (name, r) in gated_calls(&rt, id, e.now()) {
        assert_ne!(
            r,
            Some(Refusal::AuditDeadline),
            "{name} before the deadline"
        );
    }
    // Past it, every one is.
    e.advance(40);
    for (name, r) in gated_calls(&rt, id, e.now()) {
        assert_eq!(r, Some(Refusal::AuditDeadline), "{name} after the deadline");
    }
    // A valid receipt lifts every one.
    let b = pull(&rt);
    assert_eq!(submit(&rt, &e.receipt(&b, b.head)), Ok(b.head));
    for (name, r) in gated_calls(&rt, id, e.now()) {
        assert_ne!(r, Some(Refusal::AuditDeadline), "{name} after a receipt");
    }
}

#[test]
fn a_refused_signing_is_audited_as_a_denial_with_code_22() {
    let e = env();
    let rt = e.rt();
    e.advance(70);
    assert_eq!(
        rt.audit_gate_for(APP, AuditAction::KeySign),
        Err(Refusal::AuditDeadline)
    );
    assert_eq!(
        rt.audit_gate_for(APP, AuditAction::TypedSign),
        Err(Refusal::AuditDeadline)
    );
    let r = e.records();
    assert!(r.contains(&(AuditAction::KeySign as u8, 122)));
    assert!(r.contains(&(AuditAction::TypedSign as u8, 122)));
}

#[test]
fn the_epochs_and_the_history_of_earlier_epochs_come_from_the_journal() {
    let e = env();
    let rt = e.rt();
    for n in 1..=3u8 {
        let _ = rt.prepare_session(APP, ids(n), req());
    }
    let first = pull(&rt);
    drop(rt);
    let (rt, _) = Runtime::open(e.cfg(Trust::Receipts, Profile::Development)).unwrap();
    let _ = rt.prepare_session(APP, ids(4), req());
    let eps = rt.audit_epochs(SHIPPER).unwrap();
    assert_eq!(eps.len(), 2);
    assert_eq!(eps[0].epoch, first.epoch);
    assert_eq!(eps[0].records, first.head);
    assert_eq!(eps[0].prev_head, [0; 32]);
    assert_eq!(eps[0].head_hash, first.records.last().unwrap().hash());
    // The second epoch's genesis binds the head of the first.
    assert_eq!(eps[1].prev_head, eps[0].head_hash);
    assert_ne!(eps[0].audit_key, eps[1].audit_key);
    // The first epoch's records, from the journal, byte for byte.
    let h = rt.audit_history(SHIPPER, first.epoch, 0, 256).unwrap();
    assert_eq!(h.records.len() as u64, first.head);
    assert_eq!(
        h.records.iter().map(SignedAudit::hash).collect::<Vec<_>>(),
        first
            .records
            .iter()
            .map(SignedAudit::hash)
            .collect::<Vec<_>>()
    );
    let tail = rt.audit_history(SHIPPER, first.epoch, 2, 256).unwrap();
    assert_eq!(tail.records.len() as u64, first.head - 2);
    // Only the shipper reads the records. A verifier UID reads the epochs only.
    assert_eq!(
        rt.audit_history(APP, first.epoch, 0, 1).unwrap_err(),
        Refusal::Unauthorized
    );
    assert_eq!(rt.audit_epochs(APP).unwrap_err(), Refusal::Unauthorized);
}

// ---- a live audit key rotation (ADR 0036) -----------------------------------

#[test]
fn the_audit_key_rotates_while_core_runs_and_the_chain_verifies_across_it() {
    let e = env();
    let rt = e.rt();
    for n in 1..=2u8 {
        let _ = rt.prepare_session(APP, ids(n), req());
    }
    let before = pull(&rt);
    let old_key = rt.audit_epochs(SHIPPER).unwrap()[0].audit_key;
    // Only an administrator rotates.
    assert_eq!(rt.rotate_audit_key(APP).unwrap_err(), Refusal::Unauthorized);
    assert_eq!(
        rt.rotate_audit_key(SHIPPER).unwrap_err(),
        Refusal::Unauthorized
    );
    // The two refusals are audited too.
    let held = rt.audit_epochs(SHIPPER).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].records, before.head + 2);

    let eps = rt.rotate_audit_key(ADMIN).unwrap();
    assert_eq!(eps.len(), 2, "no new epoch");
    assert_eq!((eps[0].epoch, eps[1].epoch), (1, 2));
    assert_ne!(eps[1].audit_key, old_key, "the key did not change");
    assert_eq!(eps[0].audit_key, old_key);
    // The old epoch ends with the rotation record, signed by the old key. The
    // new epoch's genesis binds its head.
    assert_eq!(eps[0].records, held[0].records + 1);
    assert_eq!(eps[1].prev_head, eps[0].head_hash);
    // The shipper reads the new epoch's number and records.
    let _ = rt.prepare_session(APP, ids(3), req());
    let b = pull(&rt);
    assert_eq!(b.epoch, 2);
    assert!(!b.records.is_empty());
    let key = crate::audit::verifying_key(&eps[1].audit_key).unwrap();
    assert!(b.records.iter().all(|r| r.verify(&key)));
    let old = crate::audit::verifying_key(&old_key).unwrap();
    assert!(b.records.iter().all(|r| !r.verify(&old)));
    // The old epoch's records stay verifiable under the old key.
    let h = rt.audit_history(SHIPPER, 1, 0, 256).unwrap();
    assert!(h.records.iter().all(|r| r.verify(&old)));
    assert!(e
        .records()
        .contains(&(AuditAction::AuditKeyRotate as u8, 0)));
    // The whole journal verifies, and so does a restart on it (epoch three).
    assert!(crate::runtime::verify_audit_trail(&e.dir.path().join("journal.log")).is_ok());
    drop(rt);
    let (rt, _) = Runtime::open(e.cfg(Trust::Receipts, Profile::Development)).unwrap();
    let eps = rt.audit_epochs(SHIPPER).unwrap();
    assert_eq!(eps.len(), 3);
    assert_eq!(eps[2].prev_head, eps[1].head_hash);
    assert!(crate::runtime::verify_audit_trail(&e.dir.path().join("journal.log")).is_ok());
}

#[test]
fn a_rotation_gives_the_new_epoch_its_own_tracker_and_a_stale_receipt_is_refused() {
    let e = env();
    let rt = e.rt();
    let _ = rt.prepare_session(APP, ids(1), req());
    let stale = pull(&rt);
    rt.rotate_audit_key(ADMIN).unwrap();
    let _ = rt.prepare_session(APP, ids(2), req());
    // A receipt for epoch one's head does not advance epoch two.
    let s = e.receipt(&stale, stale.head);
    assert!(submit(&rt, &s).is_err());
    assert_eq!(rt.audit_status(ADMIN).unwrap().acknowledged, 0);
    let b = pull(&rt);
    assert_eq!(submit(&rt, &e.receipt(&b, b.head)), Ok(b.head));
    // Rotation is not gated: it works with the deadline passed.
    e.advance(120);
    assert!(rt.prepare_session(APP, ids(3), req()).is_err());
    assert_eq!(rt.rotate_audit_key(ADMIN).unwrap().len(), 3);
}

#[test]
fn defeat_run_a_rotation_that_publishes_no_key_leaves_the_new_records_unverifiable() {
    let e = env();
    let mut cfg = e.cfg(Trust::Receipts, Profile::Development);
    cfg.defeat_skip_epoch_publication = true;
    let rt = Runtime::bootstrap(cfg).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    let _ = rt.prepare_session(APP, ids(1), req());
    let eps = rt.rotate_audit_key(ADMIN).unwrap();
    // The real test above requires two epochs. With the key unpublished there
    // is one, and the new epoch's records verify under no listed key.
    assert_eq!(eps.len(), 1, "the defeat switch still published the epoch");
    let _ = rt.prepare_session(APP, ids(2), req());
    let b = pull(&rt);
    assert_eq!(b.epoch, 2);
    let key = crate::audit::verifying_key(&eps[0].audit_key).unwrap();
    assert!(b.records.iter().all(|r| !r.verify(&key)));
    assert!(crate::runtime::verify_audit_trail(&e.dir.path().join("journal.log")).is_err());
}
