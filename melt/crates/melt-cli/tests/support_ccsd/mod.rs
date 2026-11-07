//! A real CCSD for melt-cli's tests (feature `melt-deploy-db-password-via-lease`).
//!
//! Core is a real `ccsd_core::runtime::Runtime` behind the real daemon socket (`ccsd_core::daemon::Daemon`), in the
//! test process, so `melt init-host` stores its passwords over the same wire messages it sends to a shipped `ccsd`.
//! A workload's endpoint is the real Postgres broker (`ccsd_core::pg_broker::PgBroker`) asking that core over its
//! socket for every connection (`WireCore`, wire types 61 to 64). The test process is administrator, broker and
//! workload principal: one UID, the development host, as in ccsd's own daemon tests.
//!
//! Included by `#[path]` from `src/init_host.rs`'s tests and from `tests/deploy_db_broker.rs`, so not every item is
//! used by both.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::pg_broker::{PgBroker, PgBrokerConfig, WireCore};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Evidence, Runtime, SessionIds};

pub const STORE_ID: [u8; 16] = [7; 16];
/// The provider identity the broker UID serves, `melt init-host`'s default.
pub const PROVIDER: &str = "melt-pg";
pub const SCOPE: &str = "connect";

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
    tokio: tokio::runtime::Runtime,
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
    /// The verifier rule stays this UID's alone.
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
        let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
        let policy = Policy {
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
                    max_local_lifetime_secs: Some(60),
                    scopes: Some(BTreeSet::from([SCOPE.to_string()])),
                    destinations: Some(BTreeSet::from([upstream.to_string()])),
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                    ..Default::default()
                },
            }],
            sources: Default::default(),
        };
        let mut policy = policy;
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
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        {
            let _g = tokio.enter();
            let daemon = Daemon::bind(DaemonConfig {
                socket_path: socket.clone(),
                allowed_uids: BTreeSet::from([me()]),
                frame_deadline: Duration::from_secs(5),
            })
            .unwrap()
            .with_runtime(Arc::clone(&rt))
            .with_log_sink(Arc::new(|_| {}));
            tokio.spawn(daemon.run());
        }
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
            tokio,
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
            local_lifetime_secs: 60,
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

    /// Renews `session` every 21 seconds from a thread, as the daemon's fastenv watcher renews a bound session in
    /// production, until the returned guard drops. A session lives 60 seconds at most, and a deploy with its health
    /// checks can take longer on a loaded host.
    pub fn keep_alive(&self, session: [u8; 16], incarnation: [u8; 16]) -> KeepAlive {
        self.keep_alive_as(me(), session, incarnation)
    }

    /// As [`TestCcsd::keep_alive`], for a session whose principal is `uid`.
    pub fn keep_alive_as(&self, uid: u32, session: [u8; 16], incarnation: [u8; 16]) -> KeepAlive {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (rt, flag) = (Arc::clone(&self.rt), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            let mut last = std::time::Instant::now();
            while !flag.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                if last.elapsed() < Duration::from_secs(21) {
                    continue;
                }
                let seen = ccsd_core::runtime::Presence {
                    incarnation_id: incarnation,
                    service_id: [1; 16],
                    digest: [8; 32],
                    observed_at: now(),
                };
                if let Err(e) = rt.renew_session(uid, session, seen) {
                    eprintln!("session renewal refused: {e:?}");
                }
                last = std::time::Instant::now();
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
        use ccsd_core::operator_import::{import, parse_import_args, read_once};
        let uid = me().to_string();
        let args = parse_import_args(
            [
                "--path",
                path,
                "--owner-uid",
                &uid,
                "--tier",
                "1",
                "--provider",
                PROVIDER,
            ]
            .iter()
            .map(|s| s.to_string()),
        )
        .unwrap();
        let stdin = format!("{password}\n");
        let value = read_once(&mut stdin.as_bytes()).unwrap();
        import(&self.socket, &args, value, Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("vault import: {e:?}"));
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
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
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
