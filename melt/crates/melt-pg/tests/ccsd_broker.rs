//! `ConnectOptions::from_config` in both credential modes, against a real Postgres from `melt_runtime::testpg`.
//!
//! The default mode goes through the CCSD Postgres broker (ccsd ADR 0013), started by the shared test helper
//! `melt_test::ccsd::BrokeredPg` (feature `ccsd-broker`), the one a consumer app uses. Core is a real
//! `ccsd_core::runtime::Runtime` in this process, behind its daemon socket, with the system clock, a vault that holds
//! the role's password and one bound session of this test's UID, renewed while the binary runs. The broker is the real
//! `ccsd_core::pg_broker::PgBroker` on a real Unix socket, on a runtime of its own, authorized per connection by that
//! core. The role's password is random. It lives in the vault and in the helper's memory only, never in the `Config`
//! the client reads, and the helper never hands it out. Postgres uses `scram-sha-256` for the role, so a client with no
//! password could not log in on its own.
//!
//! The lower-security opt-in reads the password CCSD set in the environment at activation. Here the test stands in for
//! CCSD: it gives a role of its own a password on the same Postgres and puts it in the `Config`. CCSD's own half is
//! `ccsd/crates/core/src/env_release_tests.rs`.

use std::sync::OnceLock;
use std::time::Duration;

use melt_core::Config;
use melt_pg::{ConnectOptions, Connection, CredentialMode};
use melt_test::ccsd::{BrokeredPg, Dir, BROKERED_PG_SOCKET};

const ROLE: &str = "melt_app";
const DATABASE: &str = "melt_appdb";
/// The opt-in's role and database. The test knows this role's password, because it stands in for CCSD's activation.
const ENV_ROLE: &str = "melt_env_app";
const ENV_DATABASE: &str = "melt_env_appdb";
/// The number in the endpoint socket's name only. No TCP port is opened, and never 5432.
const SOCKET_NUMBER: u16 = BROKERED_PG_SOCKET;

/// One brokered Postgres, shared by this binary's tests.
fn db() -> &'static BrokeredPg {
    static DB: OnceLock<BrokeredPg> = OnceLock::new();
    DB.get_or_init(|| BrokeredPg::start(ROLE, DATABASE))
}

/// The opt-in role's password on [`db`]'s Postgres, made once.
fn env_password() -> &'static str {
    static PW: OnceLock<String> = OnceLock::new();
    PW.get_or_init(|| {
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let password = format!(
            "melt-pg-env-secret-{}",
            raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let d = db();
        d.psql(&format!(
            "set password_encryption = 'scram-sha-256'; create role {ENV_ROLE} login password '{password}';"
        ))
        .expect("create the role");
        d.psql(&format!("create database {ENV_DATABASE} owner {ENV_ROLE}"))
            .expect("create the database");
        password
    })
}

fn whoami(c: &mut Connection) -> (String, String) {
    let r = c
        .query("select current_user, current_database()", &[])
        .unwrap();
    let row = &r.rows[0];
    (row[0].clone().unwrap(), row[1].clone().unwrap())
}

/// The default: no password in the settings or the options, and the password reaches Postgres from CCSD's vault.
#[test]
fn the_default_connects_through_the_ccsd_broker_with_no_password() {
    let ccsd = db();
    let config = ccsd.config();
    assert_eq!(
        CredentialMode::from_config(&config),
        Ok(CredentialMode::Broker)
    );
    let mut opts = ConnectOptions::from_config(&config).unwrap();
    assert_eq!(opts.password.expose(), "", "the workload holds no password");
    assert!(!ccsd.holds_password(format!("{opts:?}").as_bytes()));
    opts.timeout = Some(Duration::from_secs(60));

    let before = ccsd.db_connects().0;
    let mut c = Connection::connect(&opts).expect("connect through the broker");
    assert_eq!(whoami(&mut c), (ROLE.to_string(), DATABASE.to_string()));
    // Queries and errors relay as usual.
    let e = c.query("select 1/0", &[]).unwrap_err();
    assert_eq!(e.sqlstate(), Some("22012"));
    assert_eq!(whoami(&mut c).0, ROLE);
    drop(c);
    assert_eq!(
        ccsd.db_connects().0,
        before + 1,
        "core authorized the connection and journaled it"
    );
}

/// The same role and database straight at Postgres, with no password, cannot log in: the broker is what holds it.
#[test]
fn without_the_broker_the_role_cannot_log_in() {
    let p = db();
    let opts = ConnectOptions {
        host: p.upstream().ip().to_string(),
        port: p.upstream().port(),
        user: ROLE.into(),
        password: melt_core::Redacted::new(String::new()),
        database: DATABASE.into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    };
    assert!(Connection::connect(&opts).is_err());
    // A local endpoint that asks for a password gets none: here the socket directory exists but nothing serves it.
    let empty = Dir::new("none");
    let mut local = ConnectOptions::from_config(&Config::from_pairs([
        ("MELT_DB_HOST", empty.0.display().to_string()),
        ("MELT_DB_PORT", SOCKET_NUMBER.to_string()),
        ("MELT_DB_USER", ROLE.to_string()),
        ("MELT_DB_NAME", DATABASE.to_string()),
    ]))
    .unwrap();
    local.timeout = Some(Duration::from_secs(10));
    let e = Connection::connect(&local).err().expect("nothing listens");
    assert!(e.to_string().contains(".s.PGSQL.6547"), "{e}");
}

/// The lower-security opt-in: the password CCSD set at activation, straight to Postgres over SCRAM.
#[test]
fn the_opt_in_connects_with_the_password_ccsd_set() {
    let p = db();
    let password = env_password();
    let config = Config::from_pairs([
        (
            "MELT_DB_CREDENTIALS",
            CredentialMode::ENVIRONMENT.to_string(),
        ),
        ("MELT_DB_HOST", p.upstream().ip().to_string()),
        ("MELT_DB_PORT", p.upstream().port().to_string()),
        ("MELT_DB_USER", ENV_ROLE.to_string()),
        ("MELT_DB_PASSWORD", password.to_string()),
        ("MELT_DB_NAME", ENV_DATABASE.to_string()),
    ]);
    assert!(CredentialMode::from_config(&config)
        .unwrap()
        .is_lower_security());
    let mut opts = ConnectOptions::from_config(&config).unwrap();
    opts.timeout = Some(Duration::from_secs(60));
    let mut c = Connection::connect(&opts).expect("connect with the password CCSD set");
    assert_eq!(
        whoami(&mut c),
        (ENV_ROLE.to_string(), ENV_DATABASE.to_string())
    );
}
