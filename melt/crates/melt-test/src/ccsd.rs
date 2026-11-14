//! A real CCSD Postgres broker in front of `melt_runtime::testpg`, for tests only (feature `ccsd-broker`).
//!
//! A database password always comes from a credential manager, and CCSD is Superfield's own (owner decisions of
//! 6 November 2026). `melt-pg`'s default credential mode reaches Postgres through the CCSD Postgres broker
//! (ccsd ADR 0013), so an app that tests its database access needs that broker in front of its test Postgres.
//! [`BrokeredPg`] is that: one call, and a `melt_core::Config` back that names the broker's socket and no password.
//!
//! Core is a real `ccsd_core::runtime::Runtime` behind the real daemon socket (`ccsd_core::daemon::Daemon`), in the
//! test process. A workload's endpoint is the real Postgres broker (`ccsd_core::pg_broker::PgBroker`) asking that core
//! over its socket for every connection (`WireCore`, wire types 61 to 64). The test process is administrator, broker
//! and workload principal: one UID, the development host, as in ccsd's own daemon tests.
//!
//! Each broker runs on a runtime of its own, never on the one core's daemon answers on, as `ccsd-pg-broker` is its own
//! process in production (the lesson of main 810564b9). Each session is renewed from a thread, as the daemon's fastenv
//! watcher renews a bound session in production, so a test longer than the 60-second session window keeps access.
//! A connection held open keeps working for as long as the session is renewed: the broker has no per-connection
//! lifetime. It reauthorizes each open connection every 2.5 seconds, and core decides those reauthorizations ahead of
//! new connections, so other clients connecting on a slow disk no longer cut it (ccsd ADR 0013 step 5, feature
//! `ccsd-broker-long-held-connection-drops`). A reauthorization core did not answer, or answered `StaleLiveness`, is
//! tried again inside the current window, and bytes keep moving while one is in flight, so one slow call on a loaded
//! host no longer cuts it either (feature `ccsd-broker-held-connection-still-reset-under-host-load`). The broker logs
//! each miss and each cut to this process's standard error with the reason and a millisecond timestamp.
//!
//! [`TestCcsd`] is the lower level that `melt-cli`'s tests, `melt init-host`'s tests and Platform's deploy harness
//! build on (`melt/crates/melt-cli/tests/support_ccsd` re-exports this module).
//!
//! [`AdminHashRelease`] is the first administrator's password in CCSD, for an app whose startup calls
//! `melt_auth::password::Passwords::bootstrap_admin` (ccsd ADR 0012, "The administrator's hash release"). It imports
//! the password under the reserved provider `ccsd-password-hash` with the code of `ccsd-ctl vault import`, and applies
//! a policy whose one rule lets this UID have that entry's Argon2id hash (action `Release`, delivery mode
//! `argon2id-hash`). It returns the socket path and the entry name, what the app passes to its startup. The caller
//! needs no ccsd-core dependency.
//!
//! Policy profile. Every policy here is the `Development` profile (`ccsd_core::policy::Mode::Development`), the one
//! profile CCSD's `Runtime::apply_policy` accepts: it refuses `Team` until quorum exists. The hash release needs no
//! more than that: it is audited `allowed`, not a development-only weak path, since no plaintext leaves core.
//!
//! The role's password is random. It lives in CCSD's vault and in this process's memory only, zeroized on drop.
//! Postgres gets a SCRAM-SHA-256 verifier made from it, never the password, so no server log can hold it. Nothing
//! here returns it, prints it, or writes it to a file or the environment.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::pg_broker::{PgBroker, PgBrokerConfig, WireCore};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{
    Config as RuntimeConfig, Evidence, Runtime, SessionIds, PASSWORD_HASH_PROVIDER as HASH_PROVIDER,
};
use zeroize::Zeroizing;

pub const STORE_ID: [u8; 16] = [7; 16];
/// The provider identity the broker UID serves, `melt init-host`'s default.
pub const PROVIDER: &str = "melt-pg";
pub const SCOPE: &str = "connect";
/// The session window core grants, in seconds. A session not renewed within it ends.
pub const SESSION_SECS: u64 = 60;
/// How long after its last bind or renewal a session is renewed. Core refuses a renewal sooner than 20 seconds after
/// the last one, and the window is [`SESSION_SECS`].
const RENEW_AFTER: Duration = Duration::from_secs(21);

pub fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn random_hex(n: usize) -> String {
    let mut raw = vec![0u8; n];
    getrandom::fill(&mut raw).unwrap();
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// A short private directory under `TMPDIR`, mode 0700, removed on drop. A socket path must fit in 108 bytes.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("mdb-{tag}-{}", random_hex(4)));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Core behind its daemon socket, with this UID as administrator and as the broker of [`PROVIDER`].
pub struct TestCcsd {
    /// The brokers and their relays. Dropped first, while core still answers, so a broker that ends a connection on
    /// the way out is not left waiting on a core that has gone.
    relays: tokio::runtime::Runtime,
    pub sock_dir: Dir,
    pub store: Dir,
    pub socket: PathBuf,
    pub rt: Arc<Runtime>,
    pub upstream: SocketAddr,
    /// The runtime core's daemon answers on, kept until drop.
    _daemon: tokio::runtime::Runtime,
}

impl TestCcsd {
    /// Starts core with a policy that lets this UID use exactly `paths` through a Postgres broker to `upstream`.
    pub fn start(upstream: SocketAddr, paths: &[&str]) -> TestCcsd {
        TestCcsd::start_with(upstream, paths, &[])
    }

    /// As [`TestCcsd::start`], and the policy also lets this UID have a SCRAM-SHA-256 verifier of each of
    /// `verifier_paths` (ccsd ADR 0013, step 10: action `Release`, delivery mode `scram-verifier`).
    pub fn start_with(upstream: SocketAddr, paths: &[&str], verifier_paths: &[&str]) -> TestCcsd {
        TestCcsd::start_for(upstream, &[me()], paths, verifier_paths)
    }

    /// As [`TestCcsd::start_with`], and the broker rule also admits each of `principals` as a session's principal:
    /// a workload that runs as another UID than this one (the root tier's service user, ccsd ADR 0013, step 13).
    /// The verifier rule stays this UID's alone. This UID stays administrator and broker.
    pub fn start_for(
        upstream: SocketAddr,
        principals: &[u32],
        paths: &[&str],
        verifier_paths: &[&str],
    ) -> TestCcsd {
        let store = Dir::new("store");
        let sock_dir = Dir::new("sock");
        let mut cfg = RuntimeConfig::new(&store.0, STORE_ID);
        cfg.admins = BTreeSet::from([me()]);
        cfg.brokers = [(me(), PROVIDER.to_string())].into_iter().collect();
        cfg.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
        // This UID is also the responder, so a test can revoke a session ([`BrokeredPg::revoke`]).
        cfg.responders = BTreeSet::from([me()]);
        let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
        let mut policy = Policy {
            store_id: STORE_ID,
            policy_epoch: 1,
            roster_epoch: 1,
            mode: Mode::Development,
            rules: vec![Rule {
                id: "melt-db".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Authorize]),
                    uids: principals.iter().copied().chain([me()]).collect(),
                    paths: paths.iter().map(|p| p.to_string()).collect(),
                    tiers: BTreeSet::from([1]),
                },
                constraints: Constraints {
                    max_local_lifetime_secs: Some(SESSION_SECS),
                    scopes: Some(BTreeSet::from([SCOPE.to_string()])),
                    destinations: Some(BTreeSet::from([upstream.to_string()])),
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                    ..Default::default()
                },
            }],
            sources: Default::default(),
        };
        if !verifier_paths.is_empty() {
            policy.rules.push(Rule {
                id: "melt-db-bootstrap".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Release]),
                    uids: BTreeSet::from([me()]),
                    paths: verifier_paths.iter().map(|p| p.to_string()).collect(),
                    tiers: BTreeSet::from([1]),
                },
                constraints: Constraints {
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::ScramVerifier])),
                    ..Default::default()
                },
            });
        }
        rt.apply_policy(me(), &policy.encode()).unwrap();
        let socket = sock_dir.0.join("core.sock");
        let tokio = serve(&rt, &socket);
        TestCcsd {
            relays: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            sock_dir,
            store,
            socket,
            rt,
            upstream,
            _daemon: tokio,
        }
    }

    /// Prepares and binds a session of this UID for `path`, as the workload's principal, for one incarnation.
    pub fn session(&self, path: &str, incarnation: [u8; 16]) -> [u8; 16] {
        self.session_as(me(), path, incarnation)
    }

    /// As [`TestCcsd::session`], with `uid` as the session's principal: only that UID's connections are admitted.
    pub fn session_as(&self, uid: u32, path: &str, incarnation: [u8; 16]) -> [u8; 16] {
        let ids = SessionIds {
            service_id: [1; 16],
            incarnation_id: incarnation,
            nonce: incarnation,
            digest: [8; 32],
            job_deadline: None,
        };
        let request = ccsd_core::policy::Request {
            action: Action::Authorize,
            uid,
            path: path.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: SESSION_SECS,
            upstream_lifetime_secs: None,
            scopes: BTreeSet::from([SCOPE.to_string()]),
            destination: Some(self.upstream.to_string()),
            delivery_mode: DeliveryMode::CcsdProxy,
        };
        let session = self.rt.prepare_session(uid, ids, request).unwrap();
        self.rt
            .bind_session(
                uid,
                session,
                Evidence {
                    incarnation_id: incarnation,
                    nonce: incarnation,
                    service_id: [1; 16],
                    digest: [8; 32],
                    observed_at: now(),
                },
            )
            .unwrap();
        session
    }

    /// Renews `session` of this UID from a thread, as the daemon's fastenv watcher renews a bound session in
    /// production, until the returned guard drops. A session lives 60 seconds at most, and a deploy with its health
    /// checks can take longer on a loaded host.
    pub fn keep_alive(&self, session: [u8; 16], incarnation: [u8; 16]) -> KeepAlive {
        self.keep_alive_as(me(), session, incarnation)
    }

    /// As [`TestCcsd::keep_alive`], for a session whose principal is `uid`. Each renewal is due [`RENEW_AFTER`] after
    /// the last bind or renewal, and a refused one is tried again every second until core takes it.
    pub fn keep_alive_as(&self, uid: u32, session: [u8; 16], incarnation: [u8; 16]) -> KeepAlive {
        let stop = Arc::new(AtomicBool::new(false));
        let (rt, flag) = (Arc::clone(&self.rt), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            let mut last = Instant::now();
            let mut tried = Instant::now();
            while !flag.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                if last.elapsed() < RENEW_AFTER || tried.elapsed() < Duration::from_secs(1) {
                    continue;
                }
                tried = Instant::now();
                let seen = ccsd_core::runtime::Presence {
                    incarnation_id: incarnation,
                    service_id: [1; 16],
                    digest: [8; 32],
                    observed_at: now(),
                };
                match rt.renew_session(uid, session, seen) {
                    Ok(_) => last = Instant::now(),
                    Err(e) => eprintln!("session renewal refused: {e:?}"),
                }
            }
        });
        KeepAlive {
            stop,
            thread: Some(thread),
        }
    }

    /// Serves `<endpoint>/.s.PGSQL.<number>` with the real broker for `role` on `database`, reading `path`, under
    /// `session`. Every connection is authorized by core over its socket.
    ///
    /// The broker runs on its own runtime, never on the one core's daemon answers on, as `ccsd-pg-broker` is its own
    /// process in production. A broker ends each connection's core request with a blocking call from the task that
    /// served it (`EndGuard` in `ccsd_core::pg_broker`). On a runtime shared with the daemon, two connections ending at
    /// once took both workers, so the daemon could not answer them or anything else until the 10-second call timeout,
    /// and a new connection in that window was refused as `refusal 0`.
    pub fn broker(
        &self,
        endpoint: &Path,
        number: u16,
        (session, incarnation): ([u8; 16], [u8; 16]),
        (path, role, database): (&str, &str, &str),
    ) {
        let authority = Arc::new(WireCore {
            socket: self.socket.clone(),
            session_id: session,
            incarnation_id: incarnation,
            timeout: Duration::from_secs(10),
        });
        let _g = self.relays.enter();
        let broker = PgBroker::bind(
            PgBrokerConfig {
                socket_dir: endpoint.to_path_buf(),
                socket_number: number,
                upstream: self.upstream,
                // testpg is on loopback, where the broker may speak plaintext to it.
                upstream_tls: None,
                path: path.into(),
                database: database.into(),
                role: role.into(),
                scopes: BTreeSet::from([SCOPE.to_string()]),
                handshake_timeout: Duration::from_secs(30),
            },
            authority,
        )
        .unwrap();
        self.relays.spawn(broker.run());
    }

    /// The administrator's import of a password into the vault at `path`: a Tier 1 entry of [`PROVIDER`] owned by this
    /// UID, as the admin role's password is imported before the first deploy. It runs the code of the shipped
    /// `ccsd-ctl vault import` (`ccsd_core::operator_import`, feature `ccsd-ctl-imports-admin-password`): the same
    /// flags, the same one-line read of standard input, and the vault made when there is none.
    pub fn import(&self, path: &str, password: &str) {
        import_entry(&self.socket, path, 1, PROVIDER, password);
    }

    /// One broker of `role` reading `path` per database in `databases`, each on an endpoint of its own under a
    /// session of its own that is renewed until the result drops: the admin role's brokers `melt init-host` reaches
    /// Postgres through (ccsd ADR 0013, step 11).
    pub fn admin_brokers(&self, path: &str, role: &str, databases: &[&str]) -> AdminBrokers {
        let mut out = AdminBrokers {
            endpoints: Vec::new(),
            _renew: Vec::new(),
        };
        for (i, db) in databases.iter().enumerate() {
            let endpoint = Dir::new(&format!("ab{i}"));
            let mut incarnation = [0u8; 16];
            getrandom::fill(&mut incarnation).unwrap();
            let session = self.session(path, incarnation);
            self.broker(
                &endpoint.0,
                ADMIN_BROKER_SOCKET,
                (session, incarnation),
                (path, role, db),
            );
            out._renew.push(self.keep_alive(session, incarnation));
            out.endpoints.push((db.to_string(), endpoint));
        }
        out
    }

    /// The vault entries CCSD holds at `path`: (owner UID, tier, provider), never a value.
    pub fn entries(&self, path: &str) -> Vec<(u32, u8, String)> {
        match self.rt.inspect_secret(me(), path) {
            Ok(info) => info
                .iter()
                .map(|i| (i.owner_uid, i.tier, i.provider.clone()))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The audit records core journaled for database connections: `(allowed, refused)`.
    pub fn db_connects(&self) -> (usize, usize) {
        let (mut allowed, mut refused) = (0, 0);
        ccsd_core::journal::replay_readonly(&self.store.0.join("journal.log"), |_, a| {
            if let Some(sa) = a {
                let r = AuditRecord::decode(&sa.bytes).unwrap();
                if r.action == AuditAction::DbConnect as u8 {
                    if r.outcome == OUTCOME_ALLOWED {
                        allowed += 1;
                    } else {
                        refused += 1;
                    }
                }
            }
            Ok(())
        })
        .unwrap();
        (allowed, refused)
    }
}

/// Serves `rt` on the real daemon socket at `socket`, for this UID only, on a runtime of its own that the caller keeps.
fn serve(rt: &Arc<Runtime>, socket: &Path) -> tokio::runtime::Runtime {
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = tokio.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.to_path_buf(),
            allowed_uids: BTreeSet::from([me()]),
            // SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: add `key_store_dir: None` if DaemonConfig gains the field.
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(Arc::clone(rt))
        // Core's phase times of a reauthorization slower than 1 s go to this process's standard error with a
        // millisecond stamp and the connection hash prefix, to join to the broker's miss and cut lines (feature
        // `ccsd-broker-reset-root-cause-core-timing`). Every other daemon line is dropped.
        .with_log_sink(Arc::new(|line| {
            let line = line.to_string();
            if line.starts_with("slow reauthorize_db_connection") {
                eprintln!("ccsd-core: {line}");
            }
        }));
        tokio.spawn(daemon.run());
    }
    tokio
}

/// The number in each admin broker's socket name, `.s.PGSQL.<n>`. No TCP port is opened, and never 5432.
pub const ADMIN_BROKER_SOCKET: u16 = 6561;

/// The admin role's brokers, one per database, served until dropped.
pub struct AdminBrokers {
    /// Each database and the endpoint directory of its broker.
    pub endpoints: Vec<(String, Dir)>,
    _renew: Vec<KeepAlive>,
}

impl AdminBrokers {
    /// `--admin-broker <database>=<endpoint>:<socket>` for each broker, as `melt init-host` takes them.
    pub fn args(&self) -> Vec<String> {
        self.endpoints
            .iter()
            .flat_map(|(db, d)| {
                [
                    "--admin-broker".to_string(),
                    format!("{db}={}:{ADMIN_BROKER_SOCKET}", d.0.display()),
                ]
            })
            .collect()
    }
}

/// Stops a [`TestCcsd::keep_alive`] renewer when dropped.
pub struct KeepAlive {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Every regular file under `dir` whose bytes hold `needle`.
pub fn files_holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                if let Ok(b) = std::fs::read(&p) {
                    if b.windows(needle.len()).any(|w| w == needle) {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

/// The number in a [`BrokeredPg`] endpoint's socket name, `.s.PGSQL.<n>`. No TCP port is opened, and never 5432.
pub const BROKERED_PG_SOCKET: u16 = 6547;

/// How a [`BrokeredPg`] starts. [`BrokeredPg::start`] takes the defaults. The two settings that differ from them are
/// for defeat runs only.
pub struct BrokeredPgBuilder {
    role: String,
    database: String,
    renew: bool,
    workload: u32,
}

impl BrokeredPgBuilder {
    /// Does not renew the session, so access ends [`SESSION_SECS`] after the bind. For the defeat run of renewal only.
    pub fn without_renewal(mut self) -> BrokeredPgBuilder {
        self.renew = false;
        self
    }

    /// Binds the session, the policy and the vault entry to `uid` instead of this process's UID, so this process's
    /// connections are a connection from another UID. For the defeat run of the peer UID check only.
    pub fn workload_uid(mut self, uid: u32) -> BrokeredPgBuilder {
        self.workload = uid;
        self
    }

    /// Starts testpg, the role and its database, core with the password in its vault, and the broker.
    pub fn start(self) -> BrokeredPg {
        BrokeredPg::start_from(self)
    }
}

/// A testpg Postgres with one SCRAM role and its database, reachable only through a real CCSD Postgres broker whose
/// core holds the role's random password. Everything stops when it drops.
///
/// ```no_run
/// let db = melt_test::ccsd::BrokeredPg::start("app", "appdb");
/// let opts = melt_pg::ConnectOptions::from_config(&db.config()).unwrap();
/// let mut c = melt_pg::Connection::connect(&opts).unwrap();
/// c.query("select 1", &[]).unwrap();
/// ```
pub struct BrokeredPg {
    // Field order is drop order: the renewer, then the brokers and core, then the endpoint, then Postgres.
    _renew: Option<KeepAlive>,
    ccsd: TestCcsd,
    session: [u8; 16],
    endpoint: Dir,
    role: String,
    database: String,
    password: Zeroizing<String>,
    pg: melt_runtime::testpg::TestPg,
}

impl BrokeredPg {
    /// Starts it with `role` owning `database`, the session renewed for as long as the result lives. Each name is a
    /// lower-case SQL identifier: letters, digits and `_`, not starting with a digit.
    pub fn start(role: &str, database: &str) -> BrokeredPg {
        BrokeredPg::builder(role, database).start()
    }

    /// The defaults of [`BrokeredPg::start`], to change for a defeat run.
    pub fn builder(role: &str, database: &str) -> BrokeredPgBuilder {
        for name in [role, database] {
            assert!(
                is_identifier(name),
                "{name:?} is not a lower-case SQL identifier"
            );
        }
        BrokeredPgBuilder {
            role: role.to_string(),
            database: database.to_string(),
            renew: true,
            workload: me(),
        }
    }

    fn start_from(b: BrokeredPgBuilder) -> BrokeredPg {
        let pg = melt_runtime::testpg::start();
        let password = Zeroizing::new(format!("brokered-pg-{}", random_hex(32)));
        // Postgres gets the verifier only. The salt and iteration count are the codec's.
        let verifier = postgres_protocol::password::scram_sha_256(password.as_bytes());
        pg.psql(&format!(
            "create role {} login password '{verifier}'",
            b.role
        ))
        .expect("create the role");
        pg.psql(&format!("create database {} owner {}", b.database, b.role))
            .expect("create the database");
        let upstream: SocketAddr = format!("{}:{}", pg.host, pg.port).parse().unwrap();
        let path = format!("/app/db/{}", b.role);
        let ccsd = TestCcsd::start_for(upstream, &[b.workload], &[&path], &[]);
        ccsd.rt.init_vault(me()).expect("make the vault");
        ccsd.rt
            .import_secret(
                me(),
                b.workload,
                &path,
                1,
                PROVIDER,
                Zeroizing::new(password.as_bytes().to_vec()),
            )
            .expect("import the role's password");
        let mut incarnation = [0u8; 16];
        getrandom::fill(&mut incarnation).unwrap();
        let session = ccsd.session_as(b.workload, &path, incarnation);
        let endpoint = Dir::new("ep");
        ccsd.broker(
            &endpoint.0,
            BROKERED_PG_SOCKET,
            (session, incarnation),
            (&path, &b.role, &b.database),
        );
        let renew = b
            .renew
            .then(|| ccsd.keep_alive_as(b.workload, session, incarnation));
        BrokeredPg {
            _renew: renew,
            ccsd,
            session,
            endpoint,
            role: b.role,
            database: b.database,
            password,
            pg,
        }
    }

    /// The settings `melt_pg::ConnectOptions::from_config` reads in the default `ccsd-broker` mode: the broker's
    /// socket directory and number, the role and the database. No password.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("MELT_DB_HOST", self.endpoint.0.display().to_string()),
            ("MELT_DB_PORT", BROKERED_PG_SOCKET.to_string()),
            ("MELT_DB_USER", self.role.clone()),
            ("MELT_DB_NAME", self.database.clone()),
        ]
    }

    /// [`BrokeredPg::env`] as a `melt_core::Config`.
    pub fn config(&self) -> melt_core::Config {
        melt_core::Config::from_pairs(self.env())
    }

    /// The broker's socket directory. The socket is `<dir>/.s.PGSQL.<BROKERED_PG_SOCKET>`.
    pub fn endpoint(&self) -> &Path {
        &self.endpoint.0
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    /// Postgres itself, which takes no login of the role without the password the broker holds.
    pub fn upstream(&self) -> SocketAddr {
        self.ccsd.upstream
    }

    /// Runs SQL as testpg's superuser, for test setup only. The output is as `melt_runtime::testpg::TestPg::psql`.
    pub fn psql(&self, sql: &str) -> Result<String, String> {
        self.pg.psql(sql)
    }

    /// The database connections core decided and journaled: `(allowed, refused)`.
    pub fn db_connects(&self) -> (usize, usize) {
        self.ccsd.db_connects()
    }

    /// Revokes the workload's session as a responder (a session-scoped denial). The broker closes every connection
    /// it holds for the session within three reauthorization windows, and core refuses every new one.
    pub fn revoke(&self) {
        let ack = self
            .ccsd
            .rt
            .deny(me(), ccsd_core::latch::Scope::Session(self.session))
            .expect("revoke the session");
        assert!(
            matches!(ack, ccsd_core::runtime::DenialAck::Durable { .. }),
            "the revocation is durable: {ack:?}"
        );
    }

    /// CCSD's store directory: the journal and the sealed vault.
    pub fn store(&self) -> &Path {
        &self.ccsd.store.0
    }

    /// Whether `bytes` hold the role's password, so a test can check a value never carries it without the password
    /// ever leaving this value.
    pub fn holds_password(&self, bytes: &[u8]) -> bool {
        let needle = self.password.as_bytes();
        bytes.windows(needle.len()).any(|w| w == needle)
    }

    /// Every regular file under `dir` that holds the role's password.
    pub fn files_holding_password(&self, dir: &Path) -> Vec<PathBuf> {
        files_holding(dir, self.password.as_bytes())
    }
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z' | '_'))
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
        && name.len() <= 63
}

/// The reserved provider identity of a password whose only release is its Argon2id hash (ccsd ADR 0012, "The
/// administrator's hash release"), as `ccsd-ctl vault import --provider` names it.
pub const PASSWORD_HASH_PROVIDER: &str = HASH_PROVIDER;
/// The entry name [`AdminHashRelease::start`] stores the first administrator's password under.
pub const ADMIN_HASH_PATH: &str = "/melt/app/first-admin";
/// The tier of that entry: Tier 1, the production tier, since only its hash leaves CCSD.
pub const ADMIN_HASH_TIER: u8 = 1;

/// How an [`AdminHashRelease`] starts. [`AdminHashRelease::start`] takes the defaults. The one setting that differs
/// from them is for a defeat run only.
pub struct AdminHashReleaseBuilder {
    path: String,
    socket_release_instead: bool,
}

impl AdminHashReleaseBuilder {
    /// Stores the password under `path` instead of [`ADMIN_HASH_PATH`].
    pub fn path(mut self, path: &str) -> AdminHashReleaseBuilder {
        self.path = path.to_string();
        self
    }

    /// Grants the entry delivery mode `socket-release` instead of `argon2id-hash`, so CCSD refuses the hash release
    /// as `policy DeliveryMode`. For the defeat run only.
    pub fn granting_socket_release_instead(mut self) -> AdminHashReleaseBuilder {
        self.socket_release_instead = true;
        self
    }

    /// Starts core behind its daemon socket, applies the policy, and imports `password` for this UID.
    pub fn start(self, password: &str) -> AdminHashRelease {
        AdminHashRelease::start_from(self, password)
    }
}

/// A real CCSD core behind its real daemon socket, holding the first administrator's password under
/// [`PASSWORD_HASH_PROVIDER`] for this UID, with a policy that releases only its Argon2id hash to this UID. An app's
/// test passes [`AdminHashRelease::socket`] and [`AdminHashRelease::path`] to its startup, which calls
/// `Passwords::bootstrap_admin`. Everything stops when it drops.
///
/// ```no_run
/// let first = melt_test::password::generate(24);
/// let ccsd = melt_test::ccsd::AdminHashRelease::start(&first);
/// # let passwords: melt_auth::password::Passwords = todo!();
/// let mut client =
///     melt_cred::ccsd::CcsdClient::connect(ccsd.socket(), std::time::Duration::from_secs(10)).unwrap();
/// passwords.bootstrap_admin("admin", &mut client, ccsd.path()).unwrap();
/// ```
///
/// Core runs in the test process, so it derives the released hash in the test's build profile, at the production cost:
/// Argon2id, 64 MiB, 3 passes, 1 lane. Unoptimized, one release took 1.8 s on an idle host and 20 to 25 s at load 35
/// to 67 on 16 cores, past the app's 10 s read, and startup failed with `WouldBlock`. Optimized, it takes about 0.1 s.
/// Cargo reads profiles only from a workspace root, so a consuming app adds these lines to its own workspace
/// `Cargo.toml` (this repository's root `Cargo.toml` carries them):
///
/// ```toml
/// [profile.dev.package.argon2]
/// opt-level = 3
/// [profile.dev.package.blake2]
/// opt-level = 3
/// ```
pub struct AdminHashRelease {
    // Field order is drop order: the daemon first, then core and its directories.
    _daemon: tokio::runtime::Runtime,
    rt: Arc<Runtime>,
    socket: PathBuf,
    path: String,
    _sock: Dir,
    store: Dir,
}

impl AdminHashRelease {
    /// Stores `password` at [`ADMIN_HASH_PATH`] and grants its `argon2id-hash` release to this UID.
    pub fn start(password: &str) -> AdminHashRelease {
        AdminHashRelease::builder().start(password)
    }

    /// The defaults of [`AdminHashRelease::start`], to change for a defeat run.
    pub fn builder() -> AdminHashReleaseBuilder {
        AdminHashReleaseBuilder {
            path: ADMIN_HASH_PATH.to_string(),
            socket_release_instead: false,
        }
    }

    fn start_from(b: AdminHashReleaseBuilder, password: &str) -> AdminHashRelease {
        let store = Dir::new("hstore");
        let sock = Dir::new("hsock");
        let mut cfg = RuntimeConfig::new(&store.0, STORE_ID);
        cfg.admins = BTreeSet::from([me()]);
        let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
        let mode = if b.socket_release_instead {
            DeliveryMode::SocketRelease
        } else {
            DeliveryMode::Argon2idHash
        };
        let policy = Policy {
            store_id: STORE_ID,
            policy_epoch: 1,
            roster_epoch: 1,
            mode: Mode::Development,
            rules: vec![Rule {
                id: "melt-first-admin".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Release]),
                    uids: BTreeSet::from([me()]),
                    paths: BTreeSet::from([b.path.clone()]),
                    tiers: BTreeSet::from([ADMIN_HASH_TIER]),
                },
                constraints: Constraints {
                    delivery_modes: Some(BTreeSet::from([mode])),
                    ..Default::default()
                },
            }],
            sources: Default::default(),
        };
        rt.apply_policy(me(), &policy.encode()).unwrap();
        let socket = sock.0.join("core.sock");
        let daemon = serve(&rt, &socket);
        import_entry(
            &socket,
            &b.path,
            ADMIN_HASH_TIER,
            PASSWORD_HASH_PROVIDER,
            password,
        );
        AdminHashRelease {
            _daemon: daemon,
            rt,
            socket,
            path: b.path,
            _sock: sock,
            store,
        }
    }

    /// CCSD's daemon socket, which the app connects to (`melt_cred::ccsd::CcsdClient::connect`).
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The entry name the app passes to `Passwords::bootstrap_admin`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The vault entries CCSD holds at the entry name: (owner UID, tier, provider), never a value.
    pub fn entries(&self) -> Vec<(u32, u8, String)> {
        match self.rt.inspect_secret(me(), &self.path) {
            Ok(info) => info
                .iter()
                .map(|i| (i.owner_uid, i.tier, i.provider.clone()))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// CCSD's store directory: the journal and the sealed vault.
    pub fn store(&self) -> &Path {
        &self.store.0
    }
}

/// The administrator's import of `password` at `path` for this UID, with the code of the shipped `ccsd-ctl vault
/// import` (`ccsd_core::operator_import`): the same flags, the same one-line read of standard input, and the vault
/// made when there is none.
fn import_entry(socket: &Path, path: &str, tier: u8, provider: &str, password: &str) {
    use ccsd_core::operator_import::{import, parse_import_args, read_once};
    let uid = me().to_string();
    let tier = tier.to_string();
    let args = parse_import_args(
        [
            "--path",
            path,
            "--owner-uid",
            &uid,
            "--tier",
            &tier,
            "--provider",
            provider,
        ]
        .iter()
        .map(|s| s.to_string()),
    )
    .unwrap();
    let stdin = format!("{password}\n");
    let value = read_once(&mut stdin.as_bytes()).unwrap();
    import(socket, &args, value, Duration::from_secs(10))
        .unwrap_or_else(|e| panic!("vault import: {e:?}"));
}
