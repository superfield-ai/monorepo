//! `melt_test::password::store_rotated_admin` as an app's test uses it: a rotated administrator in a real Postgres,
//! with no CCSD and no SQL in the test, who signs in with a full session and creates a subject.

use std::sync::Arc;

use melt_auth::authenticator::{apply as apply_auth, RevocationStore};
use melt_auth::password::{
    apply as apply_passwords, PasswordError, PasswordPolicy, Passwords, Refusal,
};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::recovery::KdfParams;
use melt_auth::session::Sessions;
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::password::{assert_absent, generate, store_rotated_admin};

const IP: &str = "198.51.100.9";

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

struct Env {
    pg: Scope,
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
        apply_passwords(&mut app).unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env { pg }
    }

    fn pool(&self) -> Pool {
        Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        )
    }

    fn passwords(&self) -> Passwords {
        let audit = AuditLog::new(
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
        );
        Passwords::new(
            self.pool(),
            Arc::new(audit),
            LoginGuard::with_defaults(),
            PasswordPolicy {
                cost: KdfParams::FLOOR,
                ..PasswordPolicy::default()
            },
        )
        .unwrap()
    }

    fn sessions(&self) -> Sessions {
        let key = generate_signing_key().unwrap();
        Sessions::new(
            Issuer::new(key.clone(), "k1"),
            Verifier::new(vec![("k1".into(), *key.verifying_key())]),
            RevocationStore::new(self.pool()),
            900,
        )
        .unwrap()
    }

    fn dump(&self) -> String {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .query(
            "select subject || ' ' || phc || ' ' || must_rotate::text || ' ' || admin::text || ' ' || bootstrap::text \
             from password_credentials order by subject",
            &[],
        )
        .unwrap()
        .rows
        .iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
    }
}

#[test]
fn a_stored_rotated_admin_signs_in_with_a_full_session_and_creates_a_subject() {
    let env = Env::new();
    let password = store_rotated_admin(&env.pool(), "root").unwrap();
    let passwords = env.passwords();
    let sessions = env.sessions();

    let signed = passwords
        .sign_in(
            &sessions,
            "root",
            &Redacted::new(password.clone()),
            IP,
            &["admin"],
        )
        .unwrap();
    assert!(
        !signed.restricted,
        "a rotated administrator gets a full session"
    );
    let claims = sessions.authenticate(&signed.session.token).unwrap();
    assert_eq!(claims.sub, "root");

    let one_time = Redacted::new(generate(24));
    passwords.create_user(&claims, "alice", &one_time).unwrap();
    let alice = passwords
        .sign_in(&sessions, "alice", &one_time, IP, &[])
        .unwrap();
    assert!(alice.restricted, "a created subject must rotate");

    // A wrong password is still refused: the stored hash is a real one, not a bypass.
    assert!(matches!(
        passwords.sign_in(
            &sessions,
            "root",
            &Redacted::new(generate(24)),
            "198.51.100.10",
            &[]
        ),
        Err(PasswordError::Refused(Refusal::WrongPassword))
    ));

    // The row is a rotated, non-bootstrap administrator stored as Argon2id, never as the password.
    let dump = env.dump();
    assert!(
        dump.contains("root $argon2id$v=19$m=19456,t=2,p=1$"),
        "{dump}"
    );
    assert!(dump.contains(" false true false"), "{dump}");
    assert_absent("password_credentials", &dump, &password);
}

#[test]
fn a_subject_stored_twice_is_refused_and_keeps_its_first_password() {
    let env = Env::new();
    let first = store_rotated_admin(&env.pool(), "root").unwrap();
    assert!(store_rotated_admin(&env.pool(), "root").is_err());
    let passwords = env.passwords();
    assert!(passwords
        .sign_in(&env.sessions(), "root", &Redacted::new(first), IP, &[])
        .is_ok());
}
