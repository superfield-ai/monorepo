//! Support-assisted recovery against real Postgres: two-person approval, a waiting period, and a cancel window.

use melt_auth::authenticator::{apply as apply_auth, Authenticator, Principal, RevocationStore};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::recovery::KdfParams;
use melt_auth::recovery_flow::{
    apply, Devices, FlowError, RecipientProof, RecoveryService, GRANT_LIFETIME_SECS,
};
use melt_auth::support_recovery::{
    apply as apply_support, SupportRecovery, SCOPE_APPROVE, SCOPE_REQUEST,
};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use p256::ecdsa::SigningKey;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

const NOW: u64 = 1_800_000_000;
const HOUR: u64 = 3600;
const DELAY: u64 = 24 * HOUR;
const WINDOW: u64 = 72 * HOUR;

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

#[derive(Default)]
struct FakeDevices {
    enrolled: Vec<String>,
    revoked: Mutex<Vec<String>>,
    notified: Mutex<Vec<String>>,
    fail_revoke: std::sync::atomic::AtomicBool,
}

impl Devices for FakeDevices {
    fn enrolled(&self, _: &str) -> Result<Vec<String>, String> {
        Ok(self.enrolled.clone())
    }
    fn revoke_all(&self, user_id: &str) -> Result<(), String> {
        if self.fail_revoke.load(Ordering::SeqCst) {
            return Err("passkey store down".into());
        }
        self.revoked.lock().unwrap().push(user_id.into());
        Ok(())
    }
    fn notify(&self, device: &str, message: &str) -> Result<(), String> {
        self.notified
            .lock()
            .unwrap()
            .push(format!("{device}|{message}"));
        Ok(())
    }
}

struct Env {
    pg: Scope,
    issuer: Arc<Issuer>,
    clock: Arc<AtomicU64>,
    devices: Arc<FakeDevices>,
    ada_key: SigningKey,
    grace_key: SigningKey,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let mut app =
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap();
        apply_auth(&mut app).unwrap();
        apply(&mut app).unwrap();
        apply_support(&mut app).unwrap();
        apply_support(&mut app).expect("applying twice is a no-op");
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            issuer: Arc::new(Issuer::new(generate_signing_key().unwrap(), "k1")),
            clock: Arc::new(AtomicU64::new(NOW)),
            devices: Arc::new(FakeDevices {
                enrolled: vec!["phone".into(), "laptop".into()],
                ..Default::default()
            }),
            ada_key: generate_signing_key().unwrap(),
            grace_key: generate_signing_key().unwrap(),
        }
    }

    fn open_proof_for(&self, user: &str) -> RecipientProof {
        let key = match user {
            "grace" => &self.grace_key,
            _ => &self.ada_key,
        };
        RecipientProof::for_open(key, user)
    }

    fn grant_proof_for(&self, grant_id: &str, user: &str) -> RecipientProof {
        let key = match user {
            "grace" => &self.grace_key,
            _ => &self.ada_key,
        };
        RecipientProof::for_grant(key, grant_id, user)
    }

    fn request_proof_for(&self, request_id: &str, user: &str) -> RecipientProof {
        let key = match user {
            "grace" => &self.grace_key,
            _ => &self.ada_key,
        };
        RecipientProof::for_request(key, request_id, user)
    }

    fn pool(&self) -> Pool {
        Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            8,
        )
    }

    fn audit(&self) -> Arc<AuditLog> {
        Arc::new(AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
        ))
    }

    fn support_with(&self, audit: Arc<AuditLog>) -> SupportRecovery {
        let clock = self.clock.clone();
        SupportRecovery::new(self.pool(), audit, self.devices.clone(), 2, WINDOW, DELAY)
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn support(&self) -> SupportRecovery {
        self.support_with(self.audit())
    }

    fn recovery(&self) -> RecoveryService {
        let clock = self.clock.clone();
        RecoveryService::new(
            self.pool(),
            self.audit(),
            self.devices.clone(),
            LoginGuard::with_defaults(),
            KdfParams::FLOOR,
        )
        .unwrap()
        .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn who(&self, kind: TokenKind, sub: &str, scopes: &[&str]) -> Principal {
        let (tok, _) = self
            .issuer
            .issue(&IssueRequest::new(kind, sub, 3600, NOW).scopes(scopes))
            .unwrap();
        Authenticator::new(
            Verifier::new(vec![("k1".into(), self.issuer.verifying_key())]),
            RevocationStore::new(self.pool()),
        )
        .with_clock(|| NOW + 1)
        .authenticate(&tok)
        .unwrap()
    }

    /// A principal built from a delegated token, bound to a task and a person.
    fn delegated(&self, sub: &str, scopes: &[&str]) -> Principal {
        let (tok, _) = self
            .issuer
            .issue(
                &IssueRequest::new(TokenKind::Delegated, sub, 600, NOW)
                    .scopes(scopes)
                    .bound_to("task-1", "sam"),
            )
            .unwrap();
        Authenticator::new(
            Verifier::new(vec![("k1".into(), self.issuer.verifying_key())]),
            RevocationStore::new(self.pool()),
        )
        .with_clock(|| NOW + 1)
        .authenticate_delegated(&tok, "task-1")
        .unwrap()
    }

    fn requester(&self) -> Principal {
        self.who(TokenKind::User, "sam", &[SCOPE_REQUEST])
    }

    fn approver(&self, name: &str) -> Principal {
        self.who(TokenKind::User, name, &[SCOPE_APPROVE])
    }

    fn advance_to(&self, t: u64) {
        self.clock.store(t, Ordering::SeqCst);
    }

    fn audit_actions(&self) -> Vec<String> {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap()
        .query(
            "select action || ':' || actor_id from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect()
    }

    fn count(&self, sql: &str) -> i64 {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .query(sql, &[])
        .unwrap()
        .rows[0][0]
            .clone()
            .unwrap()
            .parse()
            .unwrap()
    }
}

fn open(env: &Env, svc: &SupportRecovery) -> String {
    svc.open(
        &env.requester(),
        "ada",
        "lost her phone and her recovery phrase",
        &env.open_proof_for("ada"),
    )
    .unwrap()
}

#[test]
fn two_approvals_and_the_wait_yield_one_single_use_grant_and_revoke_every_device() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    assert_eq!(
        env.devices.notified.lock().unwrap().len(),
        2,
        "both devices were told a request opened"
    );

    let (s1, g1) = svc.approve(&env.approver("bob"), &id).unwrap();
    assert_eq!((s1.approvals, s1.required, g1), (1, 2, None));
    let (s2, g2) = svc.approve(&env.approver("carol"), &id).unwrap();
    assert_eq!(s2.approvals, 2);
    assert_eq!(
        g2, None,
        "two approvals are not enough before the wait is over"
    );
    assert_eq!(s2.ready_at, NOW + DELAY);
    assert_eq!(svc.finish(&id).unwrap(), None);
    assert!(env.devices.revoked.lock().unwrap().is_empty());

    env.advance_to(NOW + DELAY - 1);
    assert_eq!(svc.finish(&id).unwrap(), None, "one second early");
    env.advance_to(NOW + DELAY);
    let grant = svc.finish(&id).unwrap().expect("the wait is over");
    assert_eq!(grant.user_id, "ada");
    assert_eq!(grant.expires_at, NOW + DELAY + GRANT_LIFETIME_SECS);
    assert_eq!(
        *env.devices.revoked.lock().unwrap(),
        vec!["ada".to_string()]
    );
    assert!(
        env.devices.notified.lock().unwrap().len() >= 4,
        "and told again when it completed"
    );
    assert_eq!(svc.status(&id).unwrap().unwrap().state, "completed");

    // The grant works once for its bound recovering device and user, and never through unbound consume_grant.
    let rec = env.recovery();
    assert!(!rec.consume_grant(&grant.id, "mallory").unwrap());
    assert!(!rec.consume_grant(&grant.id, "ada").unwrap());
    let ada_proof = env.grant_proof_for(&grant.id, "ada");
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "mallory", &ada_proof)
        .unwrap());
    assert!(rec
        .consume_grant_for_recipient(&grant.id, "ada", &ada_proof)
        .unwrap());
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "ada", &ada_proof)
        .unwrap());
    // A second finish does nothing more.
    assert_eq!(svc.finish(&id).unwrap(), None);
    assert_eq!(env.devices.revoked.lock().unwrap().len(), 1);
    let audit = env.audit_actions();
    for want in [
        "recovery.support.opened:sam",
        "recovery.support.approved:bob",
        "recovery.support.approved:carol",
        "recovery.support.completed:system",
    ] {
        assert!(audit.contains(&want.to_string()), "{want} in {audit:?}");
    }
}

#[test]
fn the_last_approval_after_the_wait_returns_the_grant_at_once() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    env.advance_to(NOW + DELAY + 5);
    let (status, grant) = svc.approve(&env.approver("carol"), &id).unwrap();
    assert_eq!(status.state, "completed");
    assert!(grant.is_some());
}

#[test]
fn only_the_right_people_may_open_approve_or_cancel() {
    let env = Env::new();
    let svc = env.support();
    let ada_open = env.open_proof_for("ada");
    let mut twin = env.requester();
    twin.twin = Some("sandbox".into());
    assert!(matches!(
        svc.open(&twin, "ada", "why", &ada_open),
        Err(FlowError::Forbidden(_))
    ));
    // Opening.
    for (label, who) in [
        ("no scope", env.who(TokenKind::User, "sam", &[])),
        ("approve scope only", env.approver("sam")),
        (
            "an agent",
            env.who(TokenKind::Agent, "bot", &[SCOPE_REQUEST]),
        ),
        (
            "a worker",
            env.who(TokenKind::Worker, "w", &[SCOPE_REQUEST]),
        ),
    ] {
        assert!(
            matches!(
                svc.open(&who, "ada", "why", &ada_open),
                Err(FlowError::Forbidden(_))
            ),
            "{label}"
        );
    }
    assert!(
        matches!(
            svc.open(
                &env.who(TokenKind::User, "ada", &[SCOPE_REQUEST]),
                "ada",
                "self",
                &ada_open
            ),
            Err(FlowError::Forbidden(_))
        ),
        "not for their own account"
    );
    assert!(matches!(
        svc.open(&env.requester(), "", "why", &ada_open),
        Err(FlowError::Weak(_))
    ));
    assert!(matches!(
        svc.open(&env.requester(), "ada", "  ", &ada_open),
        Err(FlowError::Weak(_))
    ));
    assert!(matches!(
        svc.open(&env.requester(), "ada", &"x".repeat(501), &ada_open),
        Err(FlowError::Weak(_))
    ));
    let id = open(&env, &svc);
    // Approving.
    for (label, who) in [
        ("no scope", env.who(TokenKind::User, "bob", &[])),
        (
            "request scope only",
            env.who(TokenKind::User, "bob", &[SCOPE_REQUEST]),
        ),
        (
            "an agent",
            env.who(TokenKind::Agent, "bot", &[SCOPE_APPROVE]),
        ),
        (
            "a worker",
            env.who(TokenKind::Worker, "w", &[SCOPE_APPROVE]),
        ),
        ("delegated", env.delegated("w", &[SCOPE_APPROVE])),
        (
            "the requester",
            env.who(TokenKind::User, "sam", &[SCOPE_APPROVE]),
        ),
        (
            "the person recovered",
            env.who(TokenKind::User, "ada", &[SCOPE_APPROVE]),
        ),
    ] {
        assert!(
            matches!(svc.approve(&who, &id), Err(FlowError::Forbidden(_))),
            "{label}"
        );
    }
    assert_eq!(
        svc.status(&id).unwrap().unwrap().approvals,
        0,
        "nothing was stored"
    );
    // Cancelling.
    assert!(matches!(
        svc.cancel(&env.who(TokenKind::User, "mallory", &[]), &id),
        Err(FlowError::Forbidden(_))
    ));
    assert!(matches!(
        svc.cancel(&env.who(TokenKind::Agent, "ada", &[SCOPE_APPROVE]), &id),
        Err(FlowError::Forbidden(_))
    ));
    assert_eq!(svc.status(&id).unwrap().unwrap().state, "open");
}

#[test]
fn one_operator_cannot_approve_twice_and_so_cannot_reach_the_threshold_alone() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    let bob = env.approver("bob");
    svc.approve(&bob, &id).unwrap();
    // A repeat approval is a no-op that still tries to finish. It adds nothing.
    for _ in 0..3 {
        let (status, grant) = svc.approve(&bob, &id).unwrap();
        assert_eq!((status.approvals, grant), (1, None));
    }
    env.advance_to(NOW + DELAY);
    assert_eq!(
        svc.finish(&id).unwrap(),
        None,
        "one operator, however often, is not two"
    );
    assert_eq!(env.count("select count(*)::text from recovery_grants"), 0);
    assert_eq!(svc.status(&id).unwrap().unwrap().approvals, 1);
}

#[test]
fn the_threshold_and_window_are_checked_when_the_service_is_built() {
    let env = Env::new();
    let build = |required, window, delay| {
        SupportRecovery::new(
            env.pool(),
            env.audit(),
            env.devices.clone(),
            required,
            window,
            delay,
        )
    };
    assert!(
        matches!(build(1, WINDOW, DELAY), Err(FlowError::Weak(_))),
        "one approver is not M-of-N"
    );
    assert!(matches!(build(0, WINDOW, DELAY), Err(FlowError::Weak(_))));
    assert!(
        matches!(build(2, DELAY, DELAY), Err(FlowError::Weak(_))),
        "the window must outlast the wait"
    );
    assert!(matches!(build(2, HOUR, DELAY), Err(FlowError::Weak(_))));
    assert!(matches!(
        build(2, 30 * 86_400 + 1, DELAY),
        Err(FlowError::Weak(_))
    ));
    assert!(build(2, 30 * 86_400, DELAY).is_ok());
    assert!(build(2, DELAY + 1, DELAY).is_ok());
    assert!(
        build(5, WINDOW, 0).is_ok(),
        "no wait is allowed, and the two-person rule still holds"
    );
}

fn audit_count(env: &Env, action: &str) -> usize {
    env.audit_actions()
        .iter()
        .filter(|a| a.starts_with(action))
        .count()
}

#[test]
fn finishing_a_closed_or_lapsed_request_leaves_no_audit_entry_behind() {
    let env = Env::new();
    let svc = env.support();
    let done = open(&env, &svc);
    svc.approve(&env.approver("bob"), &done).unwrap();
    svc.approve(&env.approver("carol"), &done).unwrap();
    env.advance_to(NOW + DELAY);
    assert!(svc.finish(&done).unwrap().is_some());
    assert_eq!(audit_count(&env, "recovery.support.completed"), 1);
    assert_eq!(svc.finish(&done).unwrap(), None);
    assert_eq!(
        audit_count(&env, "recovery.support.completed"),
        1,
        "a second finish audits nothing"
    );
    // A lapsed request.
    let lapsed = svc
        .open(
            &env.requester(),
            "grace",
            "another",
            &env.open_proof_for("grace"),
        )
        .unwrap();
    svc.approve(&env.approver("bob"), &lapsed).unwrap();
    svc.approve(&env.approver("carol"), &lapsed).unwrap();
    env.advance_to(NOW + DELAY + WINDOW);
    assert_eq!(svc.finish(&lapsed).unwrap(), None);
    assert_eq!(
        audit_count(&env, "recovery.support.completed"),
        1,
        "a lapsed request is never audited as completed"
    );
}

#[test]
fn cancelling_a_request_that_is_already_closed_audits_nothing() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    assert!(svc
        .cancel(&env.who(TokenKind::User, "ada", &[]), &id)
        .unwrap());
    assert_eq!(audit_count(&env, "recovery.support.cancelled"), 1);
    assert!(!svc
        .cancel(&env.who(TokenKind::User, "ada", &[]), &id)
        .unwrap());
    assert_eq!(
        audit_count(&env, "recovery.support.cancelled"),
        1,
        "the second cancel changed nothing and said nothing"
    );
}

#[test]
fn a_request_lapses_when_its_window_ends() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    // Both approvals arrive early. Nobody finishes it before the window closes.
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + WINDOW);
    assert_eq!(svc.finish(&id).unwrap(), None, "the window has closed");
    assert!(matches!(
        svc.approve(&env.approver("dave"), &id),
        Err(FlowError::Weak(_))
    ));
    assert_eq!(env.count("select count(*)::text from recovery_grants"), 0);
    assert!(env.devices.revoked.lock().unwrap().is_empty());
}

#[test]
fn the_last_second_of_the_window_still_counts() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    env.advance_to(NOW + WINDOW - 1);
    let (status, grant) = svc.approve(&env.approver("carol"), &id).unwrap();
    assert!(
        grant.is_some() && status.state == "completed",
        "a second before the end is inside the window"
    );
}

#[test]
fn the_person_can_cancel_during_the_wait_and_nothing_completes_afterward() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    let before = env.devices.notified.lock().unwrap().len();
    assert!(svc
        .cancel(&env.who(TokenKind::User, "ada", &[]), &id)
        .unwrap());
    assert!(
        env.devices.notified.lock().unwrap().len() > before,
        "devices were told it was cancelled"
    );
    env.advance_to(NOW + DELAY + 10);
    assert_eq!(svc.finish(&id).unwrap(), None);
    assert!(matches!(
        svc.approve(&env.approver("dave"), &id),
        Err(FlowError::Weak(_))
    ));
    assert_eq!(svc.status(&id).unwrap().unwrap().state, "cancelled");
    assert!(
        !svc.cancel(&env.who(TokenKind::User, "ada", &[]), &id)
            .unwrap(),
        "cancelling twice does nothing"
    );
    assert!(env.devices.revoked.lock().unwrap().is_empty());
    assert!(env
        .audit_actions()
        .contains(&"recovery.support.cancelled:ada".to_string()));
}

#[test]
fn an_approver_may_cancel_and_a_finished_request_cannot_be_cancelled() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    assert!(svc.cancel(&env.approver("bob"), &id).unwrap());
    let id2 = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id2).unwrap();
    svc.approve(&env.approver("carol"), &id2).unwrap();
    env.advance_to(NOW + DELAY);
    assert!(svc.finish(&id2).unwrap().is_some());
    assert!(!svc
        .cancel(&env.who(TokenKind::User, "ada", &[]), &id2)
        .unwrap());
    assert_eq!(svc.status(&id2).unwrap().unwrap().state, "completed");
    assert!(!svc
        .cancel(
            &env.who(TokenKind::User, "ada", &[]),
            "00000000-0000-0000-0000-000000000000"
        )
        .unwrap());
}

#[test]
fn only_one_request_is_open_per_user_at_a_time() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    assert!(
        matches!(svc.open(&env.requester(), "ada", "again", &env.open_proof_for("ada")), Err(FlowError::Weak(m)) if m.contains("already open"))
    );
    assert!(
        svc.open(
            &env.requester(),
            "grace",
            "someone else",
            &env.open_proof_for("grace")
        )
        .is_ok(),
        "another user is independent"
    );
    assert!(svc
        .cancel(&env.who(TokenKind::User, "ada", &[]), &id)
        .unwrap());
    assert!(svc
        .open(
            &env.requester(),
            "ada",
            "a new one after the old one closed",
            &env.open_proof_for("ada"),
        )
        .is_ok());
}

#[test]
fn if_the_audit_store_is_down_nothing_is_opened_approved_cancelled_or_completed() {
    let env = Env::new();
    let good = env.support();
    let id = open(&env, &good);
    good.approve(&env.approver("bob"), &id).unwrap();
    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let blind = env.support_with(Arc::new(AuditLog::new(
        Pool::new(dead, 1),
        Arc::new(Kms::new(vec![(1, [2u8; 32])]).unwrap()),
    )));
    assert!(matches!(
        blind.open(
            &env.requester(),
            "grace",
            "why",
            &env.open_proof_for("grace")
        ),
        Err(FlowError::AuditUnavailable(_))
    ));
    assert!(matches!(
        blind.approve(&env.approver("carol"), &id),
        Err(FlowError::AuditUnavailable(_))
    ));
    assert!(matches!(
        blind.cancel(&env.who(TokenKind::User, "ada", &[]), &id),
        Err(FlowError::AuditUnavailable(_))
    ));
    assert_eq!(
        env.count("select count(*)::text from recovery_requests"),
        1,
        "the blind open stored nothing"
    );
    assert_eq!(
        good.status(&id).unwrap().unwrap().approvals,
        1,
        "and the blind approval stored nothing"
    );
    assert_eq!(good.status(&id).unwrap().unwrap().state, "open");
    // Completion is refused too, with both approvals in and the wait over.
    good.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    assert!(matches!(
        blind.finish(&id),
        Err(FlowError::AuditUnavailable(_))
    ));
    assert_eq!(good.status(&id).unwrap().unwrap().state, "open");
    assert!(env.devices.revoked.lock().unwrap().is_empty());
    assert!(
        good.finish(&id).unwrap().is_some(),
        "and the working audit completes it"
    );
}

#[test]
fn if_devices_cannot_be_revoked_the_request_stays_open_and_a_retry_completes_it() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    env.devices.fail_revoke.store(true, Ordering::SeqCst);
    assert!(matches!(svc.finish(&id), Err(FlowError::Devices(_))));
    assert_eq!(
        svc.status(&id).unwrap().unwrap().state,
        "open",
        "rolled back"
    );
    assert_eq!(env.count("select count(*)::text from recovery_grants"), 0);
    env.devices.fail_revoke.store(false, Ordering::SeqCst);
    assert!(svc.finish(&id).unwrap().is_some());
}

#[test]
fn racing_finishers_produce_exactly_one_grant() {
    let env = Env::new();
    let svc = Arc::new(env.support());
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    // Slow the claim so every finisher gets past the early checks before the first one commits.
    Connection::connect(&opts(&env.pg, USER, &env.pg.password, &env.pg.name("superfield_app")))
        .unwrap()
        .batch_execute(
            "create function slow_claim() returns trigger language plpgsql as $$ begin perform pg_sleep(0.6); return new; end $$;
             create trigger slow_claim before update on recovery_requests for each row execute function slow_claim();",
        )
        .unwrap();
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let svc = svc.clone();
            let id = id.clone();
            std::thread::spawn(move || svc.finish(&id).unwrap().is_some())
        })
        .collect();
    let wins = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|w| *w)
        .count();
    assert_eq!(wins, 1);
    assert_eq!(env.count("select count(*)::text from recovery_grants"), 1);
    assert_eq!(env.devices.revoked.lock().unwrap().len(), 1);
    // One "completed" entry for the one grant. The finishers that lost the claim are recorded as denied.
    let mut audit = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let completed = |c: &mut Connection, result: &str| -> i64 {
        c.query(
            "select count(*)::text from audit_log where action = 'recovery.support.completed' and result = $1",
            &[Some(result)],
        )
        .unwrap()
        .rows[0][0]
            .clone()
            .unwrap()
            .parse()
            .unwrap()
    };
    assert_eq!(completed(&mut audit, "allowed"), 1);
    assert_eq!(completed(&mut audit, "denied"), 5);
}

#[test]
fn completing_a_support_recovery_deletes_the_old_recovery_shard() {
    let env = Env::new();
    let ada = env.who(TokenKind::User, "ada", &[]);
    let service = env.recovery();
    let phrase = service
        .enroll(&ada, "ada", "second-factor-xyz-123")
        .unwrap();
    assert!(service.has_shard("ada").unwrap());

    let svc = env.support();
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    assert!(svc.finish(&id).unwrap().is_some());

    // Whoever still holds the lost phrase can no longer take the account.
    assert!(!service.has_shard("ada").unwrap());
    assert!(matches!(
        service.recover("10.0.0.1", "ada", &phrase, "second-factor-xyz-123"),
        Err(FlowError::Refused)
    ));
}

#[test]
fn a_retry_after_a_failed_finish_is_not_locked_out_as_already_approved() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    let bob = env.approver("bob");
    let carol = env.approver("carol");
    svc.approve(&bob, &id).unwrap();
    env.advance_to(NOW + DELAY);
    env.devices.fail_revoke.store(true, Ordering::SeqCst);
    // The last approval is stored, then finishing fails.
    assert!(matches!(
        svc.approve(&carol, &id),
        Err(FlowError::Devices(_))
    ));
    assert_eq!(svc.status(&id).unwrap().unwrap().approvals, 2);
    env.devices.fail_revoke.store(false, Ordering::SeqCst);
    // The same operator retries, and the request completes.
    let (status, grant) = svc.approve(&carol, &id).unwrap();
    assert!(grant.is_some(), "{status:?}");
    assert_eq!(status.approvals, 2);
}

#[test]
fn a_three_of_five_threshold_needs_three_distinct_operators() {
    let env = Env::new();
    let clock = env.clock.clone();
    let svc = SupportRecovery::new(
        env.pool(),
        env.audit(),
        env.devices.clone(),
        3,
        WINDOW,
        DELAY,
    )
    .unwrap()
    .with_clock(move || clock.load(Ordering::SeqCst));
    let id = open(&env, &svc);
    svc.approve(&env.approver("op1"), &id).unwrap();
    svc.approve(&env.approver("op2"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    assert_eq!(svc.finish(&id).unwrap(), None, "two of three");
    let (_, grant) = svc.approve(&env.approver("op3"), &id).unwrap();
    assert!(grant.is_some(), "the third completes it");
}

#[test]
fn status_of_an_unknown_request_is_none_and_approving_it_is_refused() {
    let env = Env::new();
    let svc = env.support();
    let none = "00000000-0000-0000-0000-000000000000";
    assert_eq!(svc.status(none).unwrap(), None);
    assert_eq!(svc.finish(none).unwrap(), None);
    assert!(matches!(
        svc.approve(&env.approver("bob"), none),
        Err(FlowError::Weak(_))
    ));
}

#[test]
fn distinct_recovering_device_and_approving_operator_keys_prevent_stolen_grant_consumption() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    let bob_op = env.approver("bob");
    let carol_op = env.approver("carol");
    svc.approve(&bob_op, &id).unwrap();
    svc.approve(&carol_op, &id).unwrap();
    env.advance_to(NOW + DELAY);
    let grant = svc.finish(&id).unwrap().expect("grant ready");

    let rec = env.recovery();
    let bob_key = generate_signing_key().unwrap();
    let mallory_key = generate_signing_key().unwrap();

    // 1. Bob (an approving operator) attempts to consume the grant with his own key for Ada.
    let bob_proof = RecipientProof::for_grant(&bob_key, &grant.id, "ada");
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "ada", &bob_proof)
        .unwrap());

    // 2. Mallory steals the grant ID and attempts to consume with her own key for Ada or Mallory.
    let mallory_proof = RecipientProof::for_grant(&mallory_key, &grant.id, "ada");
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "ada", &mallory_proof)
        .unwrap());
    let mallory_self_proof = RecipientProof::for_grant(&mallory_key, &grant.id, "mallory");
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "mallory", &mallory_self_proof)
        .unwrap());

    // 3. Mallory attempts to forge proof using Ada's public key but invalid signature.
    let ada_open = env.open_proof_for("ada");
    let forged_proof = RecipientProof::new(ada_open.public_key.clone(), vec![0u8; 64]);
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "ada", &forged_proof)
        .unwrap());

    // 4. Unbound consumption is refused for support recovery grants.
    assert!(!rec.consume_grant(&grant.id, "ada").unwrap());

    // 5. Grant is unburned and still valid for Ada's genuine recovering device key.
    let ada_grant_proof = env.grant_proof_for(&grant.id, "ada");
    assert!(rec
        .consume_grant_for_recipient(&grant.id, "ada", &ada_grant_proof)
        .unwrap());

    // 6. Single-use: Ada cannot consume the same grant a second time.
    assert!(!rec
        .consume_grant_for_recipient(&grant.id, "ada", &ada_grant_proof)
        .unwrap());
}

#[test]
fn lost_replies_retry_recovery_and_idempotency() {
    let env = Env::new();
    let svc = env.support();
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);

    // Initial finish completes the request and returns the grant.
    let grant = svc.finish(&id).unwrap().expect("grant ready");
    assert_eq!(audit_count(&env, "recovery.support.completed"), 1);
    assert_eq!(env.devices.revoked.lock().unwrap().len(), 1);

    // Simulate lost reply: recovering device retries via recover_grant with request proof.
    let req_proof = env.request_proof_for(&id, "ada");
    let recovered = svc
        .recover_grant(&id, &req_proof)
        .unwrap()
        .expect("recovered grant");
    assert_eq!(recovered.id, grant.id);
    assert_eq!(recovered.user_id, "ada");
    assert_eq!(recovered.recipient_key, grant.recipient_key);

    // Retrying again does not re-audit completion or re-revoke devices.
    let recovered_again = svc
        .recover_grant(&id, &req_proof)
        .unwrap()
        .expect("recovered again");
    assert_eq!(recovered_again.id, grant.id);
    assert_eq!(audit_count(&env, "recovery.support.completed"), 1);
    assert_eq!(env.devices.revoked.lock().unwrap().len(), 1);

    // Mallory with Mallory's key cannot recover the grant.
    let mallory_key = generate_signing_key().unwrap();
    let mallory_req_proof = RecipientProof::for_request(&mallory_key, &id, "ada");
    assert!(matches!(
        svc.recover_grant(&id, &mallory_req_proof),
        Err(FlowError::Forbidden(_))
    ));

    // After consumption, recover_grant returns None.
    let ada_grant_proof = env.grant_proof_for(&grant.id, "ada");
    assert!(svc
        .consume_grant(&grant.id, "ada", &ada_grant_proof)
        .unwrap());
    assert_eq!(svc.recover_grant(&id, &req_proof).unwrap(), None);

    // An expired grant also cannot be recovered or consumed.
    let id2 = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id2).unwrap();
    svc.approve(&env.approver("carol"), &id2).unwrap();
    let ready_time = NOW + 2 * DELAY;
    env.advance_to(ready_time);
    let grant2 = svc.finish(&id2).unwrap().expect("grant 2 ready");
    let req_proof2 = env.request_proof_for(&id2, "ada");
    env.advance_to(ready_time + GRANT_LIFETIME_SECS + 1);
    assert_eq!(svc.recover_grant(&id2, &req_proof2).unwrap(), None);
    let ada_grant_proof2 = env.grant_proof_for(&grant2.id, "ada");
    assert!(!svc
        .consume_grant(&grant2.id, "ada", &ada_grant_proof2)
        .unwrap());
}

#[test]
fn racing_consumption_preserves_single_use() {
    let env = Env::new();
    let svc = Arc::new(env.support());
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    let grant = svc.finish(&id).unwrap().expect("grant");
    let proof = Arc::new(env.grant_proof_for(&grant.id, "ada"));

    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let svc = svc.clone();
            let grant_id = grant.id.clone();
            let proof = proof.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                svc.consume_grant(&grant_id, "ada", &proof).unwrap()
            })
        })
        .collect();

    let wins: usize = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|w| *w)
        .count();

    assert_eq!(wins, 1, "exactly one caller consumes the grant");
    assert_eq!(
        env.count(&format!(
            "select count(*)::text from recovery_grants where id = '{}' and used = true",
            grant.id
        )),
        1
    );
}

#[test]
fn defeat_run_unbound_grant_allows_operator_takeover_while_bound_grant_refuses_it() {
    let env = Env::new();
    let svc = env.support();
    let rec = env.recovery();
    let bob_key = generate_signing_key().unwrap();

    // Case 1 (DEFEAT CONDITION): Without recipient binding, self-recovery grants have no recipient key.
    // Anyone possessing the grant ID (e.g. an observing approver Bob or Mallory) can consume the grant
    // directly via consume_grant and enroll a key for the victim without proving possession of any device key.
    let ada = env.who(TokenKind::User, "ada", &[]);
    let phrase = rec.enroll(&ada, "ada", "factor-123").unwrap();
    let unbound_grant = rec
        .recover("127.0.0.1", "ada", &phrase, "factor-123")
        .unwrap();
    assert!(unbound_grant.recipient_key.is_none());
    // Approving operator Bob consumes Ada's unbound grant directly without Ada's key:
    assert!(
        rec.consume_grant(&unbound_grant.id, "ada").unwrap(),
        "Defeat demonstration: unbound grant allows anyone with grant ID to enroll a key for victim"
    );

    // Case 2 (PROTECTED WITH RECIPIENT BINDING): Support-assisted recovery binds the grant
    // to the recovering device's P-256 public key.
    let id = open(&env, &svc);
    svc.approve(&env.approver("bob"), &id).unwrap();
    svc.approve(&env.approver("carol"), &id).unwrap();
    env.advance_to(NOW + DELAY);
    let bound_grant = svc.finish(&id).unwrap().expect("bound grant");
    assert!(bound_grant.recipient_key.is_some());

    // Approver Bob tries unbound consumption -> Refused.
    assert!(!rec.consume_grant(&bound_grant.id, "ada").unwrap());
    // Approver Bob tries with Bob's own key proof -> Refused.
    let bob_bound_proof = RecipientProof::for_grant(&bob_key, &bound_grant.id, "ada");
    assert!(!rec
        .consume_grant_for_recipient(&bound_grant.id, "ada", &bob_bound_proof)
        .unwrap());

    // Only Ada's intended recovering device key proof can consume it.
    let ada_proof = env.grant_proof_for(&bound_grant.id, "ada");
    assert!(rec
        .consume_grant_for_recipient(&bound_grant.id, "ada", &ada_proof)
        .unwrap());
}
