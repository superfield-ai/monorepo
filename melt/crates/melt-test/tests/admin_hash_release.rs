//! `melt_test::ccsd::AdminHashRelease` as an app's test uses it: the first administrator's password in a real CCSD,
//! released to `Passwords::bootstrap_admin` only as its Argon2id hash (ccsd ADR 0012, "The administrator's hash
//! release"), against a real Postgres. The test has no ccsd-core dependency of its own and no SQL that writes.
//!
//! The defeat run grants the entry `socket-release` instead of `argon2id-hash`: CCSD refuses the hash release by name
//! (`DeliveryMode`), and no administrator is stored.
//!
//! The startup-shaped test bounds the release an app's startup waits on: in a debug build, under host load, it answers
//! well under the app's 10 s CCSD read only because the workspace builds `argon2` and `blake2` at `opt-level = 3`
//! (Cargo.toml, `[profile.dev.package.argon2]`). Its defeat run removes those lines: the release then takes 20 s or
//! more at load 35 to 67 on 16 cores, and the startup read ends in `WouldBlock`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use melt_auth::authenticator::{apply as apply_auth, RevocationStore};
use melt_auth::password::{
    apply as apply_passwords, released_hash_admissible, Bootstrap, PasswordError, PasswordPolicy,
    Passwords,
};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::recovery::KdfParams;
use melt_auth::session::Sessions;
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_core::Redacted;
use melt_cred::ccsd::CcsdClient;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::ccsd::{
    me, AdminHashRelease, ADMIN_HASH_PATH, ADMIN_HASH_TIER, PASSWORD_HASH_PROVIDER,
};
use melt_test::password::{assert_absent, generate};

const ADMIN: &str = "admin";
/// The release a startup waits on stays under this, well inside the app's 10 s CCSD read.
const RELEASE_BOUND: Duration = Duration::from_secs(3);
/// CCSD core's release cost (`ccsd_core::password_hash`, `HASH_MEMORY_KIB`, `HASH_PASSES`, `HASH_LANES`), unchanged by
/// the debug-build speed-up.
const RELEASE_COST: &str = "$argon2id$v=19$m=65536,t=3,p=1$";
const IP: &str = "198.51.100.11";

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

    /// The stored credentials: (subject, phc, must_rotate, admin, bootstrap).
    fn credentials(&self) -> Vec<Vec<Option<String>>> {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .query(
            "select subject, phc, must_rotate::text, admin::text, bootstrap::text \
             from password_credentials order by subject",
            &[],
        )
        .unwrap()
        .rows
    }
}

fn client(ccsd: &AdminHashRelease) -> CcsdClient {
    CcsdClient::connect(ccsd.socket(), Duration::from_secs(10)).unwrap()
}

#[test]
fn bootstrap_admin_through_the_helper_stores_a_must_rotate_argon2id_administrator_at_the_floor() {
    let env = Env::new();
    let first = generate(24);
    let ccsd = AdminHashRelease::start(&first);
    // The helper stored one entry, for this UID, under the password-hash provider, at the entry name it returns.
    assert_eq!(ccsd.path(), ADMIN_HASH_PATH);
    assert_eq!(
        ccsd.entries(),
        vec![(me(), ADMIN_HASH_TIER, PASSWORD_HASH_PROVIDER.to_string())]
    );
    let pw = env.passwords();
    assert_eq!(
        pw.bootstrap_admin(ADMIN, &mut client(&ccsd), ccsd.path())
            .unwrap(),
        Bootstrap::Created
    );
    let rows = env.credentials();
    assert_eq!(rows.len(), 1, "one administrator");
    let row = &rows[0];
    assert_eq!(row[0].as_deref(), Some(ADMIN));
    let phc = row[1].as_deref().unwrap();
    assert!(phc.starts_with("$argon2id$v=19$"), "Argon2id: {phc}");
    assert!(released_hash_admissible(phc), "at or above the floor");
    assert_eq!(row[2].as_deref(), Some("true"), "must-rotate");
    assert_eq!(row[3].as_deref(), Some("true"), "administrator");
    assert_eq!(
        row[4].as_deref(),
        Some("true"),
        "the bootstrap administrator"
    );
    assert_absent("the stored hash", phc, &first);
    assert!(
        ccsd.store().exists(),
        "CCSD's store is kept while the helper lives"
    );
    // The hash verifies the operator's password, and the session it gives is restricted to rotation.
    let signed = pw
        .sign_in(
            &env.sessions(),
            ADMIN,
            &Redacted::new(first.clone()),
            IP,
            &[],
        )
        .unwrap();
    assert!(signed.restricted, "must-rotate gives a restricted session");
    // A second startup asks CCSD nothing and changes nothing.
    assert_eq!(
        pw.bootstrap_admin(ADMIN, &mut client(&ccsd), ccsd.path())
            .unwrap(),
        Bootstrap::AlreadyDone
    );
    assert_eq!(env.credentials(), rows);
}

#[test]
fn defeat_run_an_entry_granted_socket_release_instead_of_argon2id_hash_is_refused_by_name() {
    let env = Env::new();
    let first = generate(24);
    let ccsd = AdminHashRelease::builder()
        .granting_socket_release_instead()
        .start(&first);
    let pw = env.passwords();
    let err = pw
        .bootstrap_admin(ADMIN, &mut client(&ccsd), ccsd.path())
        .unwrap_err();
    let PasswordError::Ccsd(why) = &err else {
        panic!("expected CCSD's refusal, got {err:?}");
    };
    let why = why.to_string();
    assert!(
        why.contains("DeliveryMode"),
        "refused by the policy's delivery mode: {why}"
    );
    assert_absent("the refusal", &format!("{err} {err:?} {why}"), &first);
    assert!(env.credentials().is_empty(), "no administrator is stored");
}

#[test]
fn startup_through_a_ten_second_client_gets_the_full_cost_release_well_inside_its_read() {
    let env = Env::new();
    let first = generate(24);
    let ccsd = AdminHashRelease::start(&first);
    // One connection with the read timeout an app's startup passes (AdminHashRelease's documented caller).
    let mut startup = client(&ccsd);
    let started = Instant::now();
    let (released, _) = startup.password_hash_release(ccsd.path()).unwrap();
    let took = started.elapsed();
    eprintln!("hash release answered in {} ms", took.as_millis());
    assert!(
        took < RELEASE_BOUND,
        "the hash release took {took:?}, the bound is {RELEASE_BOUND:?}: is Cargo.toml's \
         [profile.dev.package.argon2] opt-level = 3 still there?"
    );
    assert!(
        released.starts_with(RELEASE_COST),
        "released at the production cost"
    );
    drop(released);
    let started = Instant::now();
    assert_eq!(
        env.passwords()
            .bootstrap_admin(ADMIN, &mut startup, ccsd.path())
            .unwrap(),
        Bootstrap::Created
    );
    eprintln!(
        "bootstrap_admin answered in {} ms",
        started.elapsed().as_millis()
    );
    let rows = env.credentials();
    assert_eq!(rows.len(), 1, "one administrator");
    let phc = rows[0][1].as_deref().unwrap();
    assert!(
        phc.starts_with(RELEASE_COST),
        "stored at the production cost"
    );
    assert_absent("the stored hash", phc, &first);
}
