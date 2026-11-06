//! `ConnectOptions::from_config` in both credential modes, against a real Postgres from `melt_runtime::testpg`.
//!
//! The default mode goes through the CCSD Postgres broker (ccsd ADR 0013). Core is a real `ccsd_core::runtime::Runtime`
//! in this process, with the system clock, a vault that holds the role's password and one bound session of this test's
//! UID. The broker is the real `ccsd_core::pg_broker::PgBroker` on a real Unix socket, authorized per connection by
//! that core. The role's password is random. It lives in the vault, in Postgres and in this test's setup only, never
//! in the `Config` the client reads. Postgres uses `scram-sha-256` for the role, so a client with no password could
//! not log in on its own.
//!
//! The lower-security opt-in reads the password CCSD set in the environment at activation. Here the test stands in for
//! CCSD and puts the password in the `Config`. CCSD's own half is `ccsd/crates/core/src/env_release_tests.rs`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::pg_broker::{InProcessCore, PgBroker, PgBrokerConfig};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Evidence, Liveness, Runtime, SessionIds};
use melt_core::Config;
use melt_pg::{ConnectOptions, Connection, CredentialMode};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const ADMIN: u32 = 2;
/// The broker UID core trusts. The in-process authority names it, so it need not be a real account.
const BROKER: u32 = 3000;
const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const ROLE: &str = "melt_app";
const DATABASE: &str = "melt_appdb";
const SCOPE: &str = "connect";
const INCARNATION: [u8; 16] = [101; 16];
/// The number in the endpoint socket's name only. No TCP port is opened, and never 5432.
const SOCKET_NUMBER: u16 = 6547;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Pg {
    pg: melt_runtime::testpg::TestPg,
    password: String,
}

/// One Postgres with a SCRAM role and its database, shared by this binary's tests.
fn pg() -> &'static Pg {
    static PG: OnceLock<Pg> = OnceLock::new();
    PG.get_or_init(|| {
        let pg = melt_runtime::testpg::start();
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let password = format!(
            "melt-pg-broker-secret-{}",
            raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        pg.psql(&format!(
            "set password_encryption = 'scram-sha-256'; create role {ROLE} login password '{password}';"
        ))
        .expect("create the role");
        pg.psql(&format!("create database {DATABASE} owner {ROLE}"))
            .expect("create the database");
        Pg { pg, password }
    })
}

fn upstream() -> std::net::SocketAddr {
    let p = pg();
    format!("{}:{}", p.pg.host, p.pg.port).parse().unwrap()
}

/// A short private directory under `TMPDIR`, removed on drop. A socket path must fit in 108 bytes.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let mut raw = [0u8; 4];
        getrandom::fill(&mut raw).unwrap();
        let p = std::env::temp_dir().join(format!(
            "mpb-{tag}-{}",
            raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Core with the role's password in its vault and one bound session of this UID, and the broker serving it.
struct Ccsd {
    store: Dir,
    endpoint: Dir,
    _broker: tokio::runtime::Runtime,
}

impl Ccsd {
    fn start() -> Ccsd {
        let owner = me();
        let store = Dir::new("store");
        let mut cfg = RuntimeConfig::new(&store.0, STORE);
        cfg.admins = BTreeSet::from([ADMIN]);
        cfg.brokers = [(BROKER, PROVIDER.to_string())].into_iter().collect();
        cfg.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
        let rt = Runtime::bootstrap(cfg).unwrap();
        let policy = Policy {
            store_id: STORE,
            policy_epoch: 1,
            roster_epoch: 1,
            mode: Mode::Development,
            rules: vec![Rule {
                id: "app-db".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Authorize]),
                    uids: BTreeSet::from([owner]),
                    paths: BTreeSet::from(["/app/**".to_string()]),
                    tiers: BTreeSet::from([1]),
                },
                constraints: Constraints {
                    max_local_lifetime_secs: Some(60),
                    scopes: Some(BTreeSet::from([SCOPE.to_string()])),
                    destinations: Some(BTreeSet::from([upstream().to_string()])),
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                    ..Default::default()
                },
            }],
            sources: Default::default(),
        };
        rt.apply_policy(ADMIN, &policy.encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt.import_secret(
            ADMIN,
            owner,
            PATH,
            1,
            PROVIDER,
            Zeroizing::new(pg().password.as_bytes().to_vec()),
        )
        .unwrap();
        let ids = SessionIds {
            service_id: [1; 16],
            incarnation_id: INCARNATION,
            nonce: [51; 16],
            digest: [8; 32],
            job_deadline: None,
        };
        let request = ccsd_core::policy::Request {
            action: Action::Authorize,
            uid: owner,
            path: PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: BTreeSet::from([SCOPE.to_string()]),
            destination: Some(upstream().to_string()),
            delivery_mode: DeliveryMode::CcsdProxy,
        };
        let session = rt.prepare_session(owner, ids, request).unwrap();
        rt.bind_session(
            owner,
            session,
            Evidence {
                incarnation_id: INCARNATION,
                nonce: [51; 16],
                service_id: [1; 16],
                digest: [8; 32],
                observed_at: now(),
            },
        )
        .unwrap();

        let endpoint = Dir::new("ep");
        let authority = Arc::new(InProcessCore {
            rt: Arc::new(rt),
            broker_uid: BROKER,
            session_id: session,
            live: Arc::new(|| Liveness {
                incarnation_id: INCARNATION,
                observed_at: now(),
            }),
        });
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        {
            let _g = tokio_rt.enter();
            let broker = PgBroker::bind(
                PgBrokerConfig {
                    socket_dir: endpoint.0.clone(),
                    socket_number: SOCKET_NUMBER,
                    upstream: upstream(),
                    // testpg is on loopback, where the broker may speak plaintext to it.
                    upstream_tls: None,
                    path: PATH.into(),
                    database: DATABASE.into(),
                    role: ROLE.into(),
                    scopes: BTreeSet::from([SCOPE.to_string()]),
                    handshake_timeout: Duration::from_secs(30),
                },
                authority,
            )
            .unwrap();
            tokio_rt.spawn(broker.run());
        }
        Ccsd {
            store,
            endpoint,
            _broker: tokio_rt,
        }
    }

    /// The workload's settings in the default mode: the broker's socket directory and number, and no password.
    fn config(&self) -> Config {
        Config::from_pairs([
            ("MELT_DB_HOST", self.endpoint.0.display().to_string()),
            ("MELT_DB_PORT", SOCKET_NUMBER.to_string()),
            ("MELT_DB_USER", ROLE.to_string()),
            ("MELT_DB_NAME", DATABASE.to_string()),
        ])
    }

    /// The `DbConnect` uses core allowed and journaled.
    fn connects(&self) -> usize {
        let mut n = 0;
        ccsd_core::journal::replay_readonly(&self.store.0.join("journal.log"), |_, a| {
            if let Some(sa) = a {
                let r = AuditRecord::decode(&sa.bytes).unwrap();
                if r.action == AuditAction::DbConnect as u8 && r.outcome == OUTCOME_ALLOWED {
                    n += 1;
                }
            }
            Ok(())
        })
        .unwrap();
        n
    }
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
    let ccsd = Ccsd::start();
    let config = ccsd.config();
    assert_eq!(
        CredentialMode::from_config(&config),
        Ok(CredentialMode::Broker)
    );
    let mut opts = ConnectOptions::from_config(&config).unwrap();
    assert_eq!(opts.password.expose(), "", "the workload holds no password");
    assert!(!format!("{opts:?}").contains(&pg().password));
    opts.timeout = Some(Duration::from_secs(60));

    let before = ccsd.connects();
    let mut c = Connection::connect(&opts).expect("connect through the broker");
    assert_eq!(whoami(&mut c), (ROLE.to_string(), DATABASE.to_string()));
    // Queries and errors relay as usual.
    let e = c.query("select 1/0", &[]).unwrap_err();
    assert_eq!(e.sqlstate(), Some("22012"));
    assert_eq!(whoami(&mut c).0, ROLE);
    drop(c);
    assert_eq!(
        ccsd.connects(),
        before + 1,
        "core authorized the connection and journaled it"
    );
}

/// The same role and database straight at Postgres, with no password, cannot log in: the broker is what holds it.
#[test]
fn without_the_broker_the_role_cannot_log_in() {
    let p = pg();
    let opts = ConnectOptions {
        host: p.pg.host.into(),
        port: p.pg.port,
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
    let p = pg();
    let config = Config::from_pairs([
        (
            "MELT_DB_CREDENTIALS",
            CredentialMode::ENVIRONMENT.to_string(),
        ),
        ("MELT_DB_HOST", p.pg.host.to_string()),
        ("MELT_DB_PORT", p.pg.port.to_string()),
        ("MELT_DB_USER", ROLE.to_string()),
        ("MELT_DB_PASSWORD", p.password.clone()),
        ("MELT_DB_NAME", DATABASE.to_string()),
    ]);
    assert!(CredentialMode::from_config(&config)
        .unwrap()
        .is_lower_security());
    let mut opts = ConnectOptions::from_config(&config).unwrap();
    opts.timeout = Some(Duration::from_secs(60));
    let mut c = Connection::connect(&opts).expect("connect with the password CCSD set");
    assert_eq!(whoami(&mut c), (ROLE.to_string(), DATABASE.to_string()));
}
