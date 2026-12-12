//! Recovery against real Postgres: one-time phrases, all-or-nothing completion, audit-first, and abuse limits.

use melt_auth::authenticator::{apply as apply_auth, Authenticator, Principal, RevocationStore};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::recovery::KdfParams;
use melt_auth::recovery_flow::{apply, Devices, FlowError, RecoveryService, GRANT_LIFETIME_SECS};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NOW: u64 = 1_800_000_000;
const FACTOR: &str = "correct horse battery";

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
    fail_revoke: bool,
    fail_notify_for: Option<String>,
}

impl Devices for FakeDevices {
    fn enrolled(&self, _: &str) -> Result<Vec<String>, String> {
        Ok(self.enrolled.clone())
    }
    fn revoke_all(&self, user_id: &str) -> Result<(), String> {
        if self.fail_revoke {
            return Err("passkey store down".into());
        }
        self.revoked.lock().unwrap().push(user_id.into());
        Ok(())
    }
    fn notify(&self, device: &str, message: &str) -> Result<(), String> {
        if self.fail_notify_for.as_deref() == Some(device) {
            return Err("unreachable".into());
        }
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
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            issuer: Arc::new(Issuer::new(generate_signing_key().unwrap(), "k1")),
            clock: Arc::new(AtomicU64::new(NOW)),
        }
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

    fn service_with(&self, devices: Arc<dyn Devices>, audit: Arc<AuditLog>) -> RecoveryService {
        let clock = self.clock.clone();
        RecoveryService::new(
            self.pool(),
            audit,
            devices,
            LoginGuard::with_defaults(),
            KdfParams::FLOOR,
        )
        .unwrap()
        .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn service(&self, devices: Arc<dyn Devices>) -> RecoveryService {
        self.service_with(devices, self.audit())
    }

    fn person(&self, kind: TokenKind, sub: &str) -> Principal {
        let (tok, _) = self
            .issuer
            .issue(&IssueRequest::new(kind, sub, 3600, NOW))
            .unwrap();
        Authenticator::new(
            Verifier::new(vec![("k1".into(), self.issuer.verifying_key())]),
            RevocationStore::new(self.pool()),
        )
        .with_clock(|| NOW + 1)
        .authenticate(&tok)
        .unwrap()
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
            "select action || ':' || resource_id || ':' || result from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect()
    }

    fn count(&self, table: &str) -> i64 {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .query(&format!("select count(*)::text from {table}"), &[])
        .unwrap()
        .rows[0][0]
            .clone()
            .unwrap()
            .parse()
            .unwrap()
    }
}

fn devices() -> Arc<FakeDevices> {
    Arc::new(FakeDevices {
        enrolled: vec!["phone".into(), "laptop".into()],
        ..Default::default()
    })
}

fn enrolled(env: &Env, svc: &RecoveryService) -> String {
    svc.enroll(&env.person(TokenKind::User, "ada"), "ada", FACTOR)
        .unwrap()
        .to_string()
}

#[test]
fn a_recovery_revokes_every_device_notifies_each_and_yields_one_single_use_grant() {
    let env = Env::new();
    let dev = devices();
    let svc = env.service(dev.clone());
    let phrase = enrolled(&env, &svc);
    assert!(svc.has_shard("ada").unwrap());

    let grant = svc.recover("10.0.0.1", "ada", &phrase, FACTOR).unwrap();
    assert_eq!(grant.user_id, "ada");
    assert_eq!(grant.expires_at, NOW + GRANT_LIFETIME_SECS);
    assert_eq!(*dev.revoked.lock().unwrap(), vec!["ada".to_string()]);
    let notes = dev.notified.lock().unwrap().clone();
    assert_eq!(notes.len(), 2);
    assert!(
        notes.iter().any(|n| n.starts_with("phone|"))
            && notes.iter().any(|n| n.starts_with("laptop|"))
    );
    assert!(notes
        .iter()
        .all(|n| !n.contains(&phrase) && !n.contains(FACTOR)));

    // The shard is spent: the same phrase never works twice.
    assert!(!svc.has_shard("ada").unwrap());
    assert!(matches!(
        svc.recover("10.0.0.2", "ada", &phrase, FACTOR),
        Err(FlowError::Refused)
    ));

    // The grant works once, for its own user only.
    assert!(!svc.consume_grant(&grant.id, "mallory").unwrap());
    assert!(svc.consume_grant(&grant.id, "ada").unwrap());
    assert!(!svc.consume_grant(&grant.id, "ada").unwrap());

    let audit = env.audit_actions();
    for want in [
        "recovery.enroll:ada:allowed",
        "recovery.attempt:ada:allowed",
        "recovery.succeeded:ada:allowed",
    ] {
        assert!(audit.contains(&want.to_string()), "{want} in {audit:?}");
    }
}

#[test]
fn a_grant_expires() {
    let env = Env::new();
    let svc = env.service(devices());
    let phrase = enrolled(&env, &svc);
    let grant = svc.recover("10.0.0.1", "ada", &phrase, FACTOR).unwrap();
    env.clock.store(NOW + GRANT_LIFETIME_SECS, Ordering::SeqCst);
    assert!(
        !svc.consume_grant(&grant.id, "ada").unwrap(),
        "expired at the deadline"
    );
    env.clock
        .store(NOW + GRANT_LIFETIME_SECS - 1, Ordering::SeqCst);
    assert!(
        svc.consume_grant(&grant.id, "ada").unwrap(),
        "valid a second before"
    );
}

#[test]
fn wrong_input_unknown_users_and_bad_phrases_all_look_the_same_and_change_nothing() {
    let env = Env::new();
    let dev = devices();
    let svc = env.service(dev.clone());
    let phrase = enrolled(&env, &svc);
    let other = {
        let s2 = env.service(devices());
        s2.enroll(&env.person(TokenKind::User, "bob"), "bob", FACTOR)
            .unwrap()
            .to_string()
    };
    let cases: [(&str, &str, &str, &str); 4] = [
        (
            "wrong factor",
            "ada",
            phrase.as_str(),
            "not the second factor",
        ),
        ("someone else's phrase", "ada", other.as_str(), FACTOR),
        ("unknown user", "nobody", phrase.as_str(), FACTOR),
        ("not a phrase", "ada", "hello world", FACTOR),
    ];
    for (i, (label, user, p, f)) in cases.iter().enumerate() {
        let ip = format!("10.1.0.{i}");
        let e = svc.recover(&ip, user, p, f).unwrap_err();
        assert!(matches!(e, FlowError::Refused), "{label}: {e}");
        assert_eq!(e.to_string(), "recovery refused");
    }
    assert!(dev.revoked.lock().unwrap().is_empty());
    assert!(dev.notified.lock().unwrap().is_empty());
    assert_eq!(env.count("recovery_grants"), 0);
    assert!(
        svc.has_shard("ada").unwrap(),
        "failed attempts do not spend the shard"
    );
    let audit = env.audit_actions();
    assert_eq!(
        audit
            .iter()
            .filter(|a| a.starts_with("recovery.failed:"))
            .count(),
        4
    );
    assert!(
        audit.contains(&"recovery.failed:nobody:denied".to_string()),
        "unknown users leave a trace too"
    );
}

#[test]
fn repeated_failures_are_slowed_and_a_correct_attempt_waits_its_turn() {
    let env = Env::new();
    let svc = env.service(devices());
    let phrase = enrolled(&env, &svc);
    for _ in 0..4 {
        let _ = svc.recover("10.2.0.1", "ada", &phrase, "wrong wrong wrong");
    }
    let e = svc.recover("10.2.0.1", "ada", &phrase, FACTOR).unwrap_err();
    assert!(matches!(e, FlowError::RateLimited(_)), "{e}");
    let e = svc.recover("10.9.9.9", "ada", &phrase, FACTOR).unwrap_err();
    assert!(
        matches!(e, FlowError::RateLimited(_)),
        "the account is slowed from every address: {e}"
    );
    assert!(svc.has_shard("ada").unwrap());
}

#[test]
fn if_the_audit_store_is_down_nothing_is_recovered_or_enrolled() {
    let env = Env::new();
    let good = env.service(devices());
    let phrase = enrolled(&env, &good);
    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let dev = devices();
    let blind = env.service_with(
        dev.clone(),
        Arc::new(AuditLog::new(
            Pool::new(dead, 1),
            Arc::new(Kms::new(vec![(1, [2u8; 32])]).unwrap()),
        )),
    );
    assert!(matches!(
        blind.recover("10.3.0.1", "ada", &phrase, FACTOR),
        Err(FlowError::AuditUnavailable(_))
    ));
    assert!(
        matches!(
            blind.recover("10.3.0.3", "ada", &phrase, "wrong wrong wrong"),
            Err(FlowError::AuditUnavailable(_))
        ),
        "the attempt is audited before anything is checked"
    );
    assert!(matches!(
        blind.enroll(
            &env.person(TokenKind::User, "ada"),
            "ada",
            "another second factor"
        ),
        Err(FlowError::AuditUnavailable(_))
    ));
    assert!(dev.revoked.lock().unwrap().is_empty());
    assert!(good.has_shard("ada").unwrap());
    // The original shard still works, so the failed enrollment changed nothing.
    assert!(good.recover("10.3.0.2", "ada", &phrase, FACTOR).is_ok());
}

#[test]
fn if_devices_cannot_be_revoked_the_shard_survives_and_no_grant_exists() {
    let env = Env::new();
    let dev = Arc::new(FakeDevices {
        enrolled: vec!["phone".into()],
        fail_revoke: true,
        ..Default::default()
    });
    let svc = env.service(dev.clone());
    let phrase = enrolled(&env, &svc);
    let e = svc.recover("10.4.0.1", "ada", &phrase, FACTOR).unwrap_err();
    assert!(matches!(e, FlowError::Devices(_)), "{e}");
    assert!(svc.has_shard("ada").unwrap(), "rolled back");
    assert_eq!(env.count("recovery_grants"), 0);
    // Positive control: with working devices the very same phrase then succeeds.
    let ok = env.service(devices());
    assert!(ok.recover("10.4.0.2", "ada", &phrase, FACTOR).is_ok());
}

#[test]
fn an_unreachable_device_is_audited_and_does_not_block_recovery() {
    let env = Env::new();
    let dev = Arc::new(FakeDevices {
        enrolled: vec!["phone".into(), "laptop".into()],
        fail_notify_for: Some("phone".into()),
        ..Default::default()
    });
    let svc = env.service(dev.clone());
    let phrase = enrolled(&env, &svc);
    svc.recover("10.5.0.1", "ada", &phrase, FACTOR).unwrap();
    assert_eq!(
        dev.notified.lock().unwrap().len(),
        1,
        "the reachable device was told"
    );
    assert!(env
        .audit_actions()
        .contains(&"recovery.notify_failed:ada:denied".to_string()));
}

#[test]
fn only_a_person_can_set_up_their_own_recovery() {
    let env = Env::new();
    let svc = env.service(devices());
    let mut twin = env.person(TokenKind::User, "ada");
    twin.twin = Some("sandbox".into());
    assert!(matches!(
        svc.enroll(&twin, "ada", FACTOR),
        Err(FlowError::Forbidden(_))
    ));
    for (label, who) in [
        ("another user", env.person(TokenKind::User, "mallory")),
        ("an agent", env.person(TokenKind::Agent, "ada")),
        ("a worker", env.person(TokenKind::Worker, "ada")),
    ] {
        let e = svc.enroll(&who, "ada", FACTOR).unwrap_err();
        assert!(matches!(e, FlowError::Forbidden(_)), "{label}: {e}");
    }
    assert!(!svc.has_shard("ada").unwrap());
    let weak = svc
        .enroll(&env.person(TokenKind::User, "ada"), "ada", "short")
        .unwrap_err();
    assert!(matches!(weak, FlowError::Weak(_)));
    assert!(!svc.has_shard("ada").unwrap());
}

#[test]
fn enrolling_again_replaces_the_old_phrase() {
    let env = Env::new();
    let svc = env.service(devices());
    let old = enrolled(&env, &svc);
    let new = svc
        .enroll(&env.person(TokenKind::User, "ada"), "ada", FACTOR)
        .unwrap()
        .to_string();
    assert_ne!(old, new);
    assert!(matches!(
        svc.recover("10.6.0.1", "ada", &old, FACTOR),
        Err(FlowError::Refused)
    ));
    assert!(svc.recover("10.6.0.2", "ada", &new, FACTOR).is_ok());
}

#[test]
fn racing_recoveries_with_the_right_phrase_produce_exactly_one_grant() {
    let env = Env::new();
    let dev = devices();
    let svc = Arc::new(env.service(dev.clone()));
    let phrase = enrolled(&env, &svc);
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let svc = svc.clone();
            let phrase = phrase.clone();
            std::thread::spawn(move || {
                svc.recover(&format!("10.7.0.{i}"), "ada", &phrase, FACTOR)
                    .is_ok()
            })
        })
        .collect();
    let wins = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|w| *w)
        .count();
    assert_eq!(wins, 1);
    assert_eq!(env.count("recovery_grants"), 1);
    assert_eq!(dev.revoked.lock().unwrap().len(), 1);
    // One "succeeded" entry for the one grant. The five that lost the race are recorded as failed.
    let audit = env.audit_actions();
    let count = |want: &str| audit.iter().filter(|a| a.as_str() == want).count();
    assert_eq!(count("recovery.attempt:ada:allowed"), 6, "{audit:?}");
    assert_eq!(count("recovery.succeeded:ada:allowed"), 1, "{audit:?}");
    assert_eq!(count("recovery.failed:ada:denied"), 5, "{audit:?}");
    // A racer that reads the shard before the winner spends it verifies, then loses at the delete. One that reads it
    // after finds no shard and fails without verifying. Which one each racer is depends on how long the hash takes
    // (an optimized argon2 in the dev profile, Cargo.toml), so only the bounds are fixed.
    let verified = count("recovery.verified:ada:allowed");
    assert!((1..=6).contains(&verified), "{audit:?}");
}

#[test]
fn the_shard_at_rest_holds_neither_phrase_nor_second_factor() {
    let env = Env::new();
    let svc = env.service(devices());
    let phrase = enrolled(&env, &svc);
    let stored = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap()
    .query("select shard from recovery_shards", &[])
    .unwrap()
    .rows[0][0]
        .clone()
        .unwrap();
    assert!(stored.starts_with("v1$"));
    assert!(!stored.contains(FACTOR));
    let longest = phrase.split(' ').max_by_key(|w| w.len()).unwrap();
    assert!(!stored.contains(longest));
}

fn audit_admin(env: &Env) -> Connection {
    Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap()
}

#[test]
fn if_the_success_audit_cannot_be_written_nothing_is_spent_or_granted() {
    let env = Env::new();
    let dev = devices();
    let svc = env.service(dev.clone());
    let phrase = enrolled(&env, &svc);
    // The attempt entry is written, then the success entry is refused by the audit database.
    audit_admin(&env)
        .batch_execute(
            "create function refuse_success() returns trigger language plpgsql as $$ begin raise exception 'no'; end $$;
             create trigger refuse_success before insert on audit_log for each row when (new.action = 'recovery.succeeded') execute function refuse_success();",
        )
        .unwrap();
    let e = svc.recover("10.8.0.1", "ada", &phrase, FACTOR).unwrap_err();
    assert!(matches!(e, FlowError::AuditUnavailable(_)), "{e}");
    assert!(svc.has_shard("ada").unwrap());
    assert!(dev.revoked.lock().unwrap().is_empty());
    assert_eq!(env.count("recovery_grants"), 0);
    // Positive control: with the trigger gone the same phrase works.
    audit_admin(&env)
        .batch_execute("drop trigger refuse_success on audit_log")
        .unwrap();
    assert!(svc.recover("10.8.0.2", "ada", &phrase, FACTOR).is_ok());
}

#[test]
fn a_shard_replaced_while_a_recovery_is_in_flight_is_not_spent_by_it() {
    let env = Env::new();
    let svc = Arc::new(env.service(devices()));
    let old = enrolled(&env, &svc);
    // Hold the recovery between verification and completion by stalling the verified audit entry.
    audit_admin(&env)
        .batch_execute(
            "create function stall() returns trigger language plpgsql as $$ begin perform pg_sleep(3); return new; end $$;
             create trigger stall before insert on audit_log for each row when (new.action = 'recovery.verified') execute function stall();",
        )
        .unwrap();
    let racing = {
        let svc = svc.clone();
        let old = old.clone();
        std::thread::spawn(move || svc.recover("10.9.0.1", "ada", &old, FACTOR))
    };
    std::thread::sleep(Duration::from_millis(1200));
    let new = svc
        .enroll(&env.person(TokenKind::User, "ada"), "ada", FACTOR)
        .unwrap()
        .to_string();
    let result = racing.join().unwrap();
    assert!(matches!(result, Err(FlowError::Refused)), "{result:?}");
    assert!(
        svc.has_shard("ada").unwrap(),
        "the replacement was not spent"
    );
    assert_eq!(env.count("recovery_grants"), 0);
    audit_admin(&env)
        .batch_execute("drop trigger stall on audit_log")
        .unwrap();
    assert!(
        svc.recover("10.9.0.2", "ada", &new, FACTOR).is_ok(),
        "the new phrase still works"
    );
}

#[test]
fn a_success_clears_the_failure_count() {
    let env = Env::new();
    let svc = env.service(devices());
    let mut phrase = enrolled(&env, &svc);
    for round in 0..2 {
        // Each successful recovery clears the account's failures. Address failures remain intact,
        // so use a different address to isolate the account reset.
        let ip = if round == 0 { "10.10.0.1" } else { "10.10.0.2" };
        for _ in 0..2 {
            let e = svc
                .recover(ip, "ada", &phrase, "wrong wrong wrong")
                .unwrap_err();
            assert!(matches!(e, FlowError::Refused), "round {round}: {e}");
        }
        svc.recover(ip, "ada", &phrase, FACTOR)
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        phrase = svc
            .enroll(&env.person(TokenKind::User, "ada"), "ada", FACTOR)
            .unwrap()
            .to_string();
    }
}

/// A recovery for an unknown user runs the same key derivation, against a decoy shard, as one for a known user, so
/// its cost does not reveal which users exist. The two kinds of attempt alternate, and each round flips which kind
/// goes first, so a burst of host load lands on both kinds alike rather than on one batch. Each class is judged by its
/// fastest attempt: load only ever adds time, so the fastest of [`ROUNDS`] is that class's own cost. Three known users
/// take [`ROUNDS`] attempts between them, three each, so none passes the account's free failures and is turned away
/// cheaply by the rate limit, which would make a known user look fast.
#[test]
fn an_unknown_user_costs_about_the_same_as_a_known_one() {
    const ROUNDS: usize = 9;
    const KNOWN: [&str; 3] = ["ada", "bea", "cyd"];
    let env = Env::new();
    let svc = env.service(devices());
    let phrases: Vec<String> = KNOWN
        .iter()
        .map(|u| {
            svc.enroll(&env.person(TokenKind::User, u), u, FACTOR)
                .unwrap()
                .to_string()
        })
        .collect();
    let time = |user: &str, phrase: &str, ip: &str| {
        let t = std::time::Instant::now();
        let r = svc.recover(ip, user, phrase, "wrong wrong wrong");
        let took = t.elapsed();
        // A rate-limited or otherwise cut-short attempt would measure the limiter, not the check.
        assert!(matches!(r, Err(FlowError::Refused)), "{user}: {r:?}");
        took
    };
    let (mut known, mut unknown) = (Vec::new(), Vec::new());
    for round in 0..ROUNDS {
        let k = round % KNOWN.len();
        let known_attempt = || time(KNOWN[k], &phrases[k], &format!("10.11.0.{round}"));
        let unknown_attempt = || {
            time(
                &format!("ghost{round}"),
                &phrases[k],
                &format!("10.12.0.{round}"),
            )
        };
        if round % 2 == 0 {
            known.push(known_attempt());
            unknown.push(unknown_attempt());
        } else {
            unknown.push(unknown_attempt());
            known.push(known_attempt());
        }
    }
    let (k, u) = (*known.iter().min().unwrap(), *unknown.iter().min().unwrap());
    assert!(
        u * 2 >= k,
        "unknown {u:?} is much faster than known {k:?}, so timing reveals which users exist \
         (known {known:?}, unknown {unknown:?})"
    );
}
