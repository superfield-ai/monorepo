//! The dev loop collector: the `anomaly` OTLP/HTTP receiver on `melt-pg`, with tenant-bound credentials and
//! bounded retention. One deployment takes OTLP traces and logs from `workctl`, `flowd`, and CI containers and
//! writes them to the `episodes` schema, where every row carries the tenant its credential named.
//!
//! Configuration is read once at start and fails fast. The retention window is required and capped at
//! [`MAX_RETENTION`], so no deployment can keep telemetry forever. A prune runs at start, which also proves the
//! database is reachable and the grants are right, and then on every [`PRUNE_INTERVAL_KEY`].
//!
//! `docs/loop-collector.md` documents the deployment.

use crate::store::Store;
use anomaly::receiver::{Credential, Receiver, ReceiverConfig, Server};
use anomaly::store::{StoreError, Written};
use melt_core::{Config, Redacted};
use melt_pg::{ConnectOptions, Connection, PgError, Pool};
use std::net::{SocketAddr, TcpListener};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `host:port` to listen on. Default `0.0.0.0:4318`, the OTLP/HTTP port.
pub const LISTEN_KEY: &str = "MELT_COLLECTOR_LISTEN";
/// Credentials as `tenant:token` entries separated by whitespace or commas.
pub const CREDENTIALS_KEY: &str = "MELT_COLLECTOR_CREDENTIALS";
/// A file of credentials, one `tenant:token` per line, `#` comments allowed. Normally a read-only melt-runtime
/// secret mount.
pub const CREDENTIALS_FILE_KEY: &str = "MELT_COLLECTOR_CREDENTIALS_FILE";
/// How long telemetry is kept, such as `72h` or `7d`. Required. At most [`MAX_RETENTION`].
pub const RETENTION_KEY: &str = "MELT_COLLECTOR_RETENTION";
/// How often the prune runs. Default `60s`. Never longer than the retention.
pub const PRUNE_INTERVAL_KEY: &str = "MELT_COLLECTOR_PRUNE_INTERVAL";
/// Largest request body in bytes, decompressed.
pub const MAX_BODY_KEY: &str = "MELT_COLLECTOR_MAX_BODY_BYTES";
/// Threads that answer requests.
pub const WORKERS_KEY: &str = "MELT_COLLECTOR_WORKERS";
/// Database connections the collector may hold.
pub const POOL_KEY: &str = "MELT_COLLECTOR_POOL";
/// The database role the seed grants to. Used by `melt-collector seed` only.
pub const APP_ROLE_KEY: &str = "MELT_COLLECTOR_APP_ROLE";
/// Database settings, shared with `melt migrate`.
pub const DB_KEYS: [&str; 5] = [
    "MELT_DB_HOST",
    "MELT_DB_PORT",
    "MELT_DB_USER",
    "MELT_DB_PASSWORD",
    "MELT_DB_NAME",
];

/// No deployment keeps telemetry longer than this.
pub const MAX_RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// A retention shorter than this would drop telemetry before anyone could read it.
pub const MIN_RETENTION: Duration = Duration::from_secs(60);
pub const MIN_PRUNE_INTERVAL: Duration = Duration::from_secs(1);
pub const DEFAULT_LISTEN: &str = "0.0.0.0:4318";
pub const DEFAULT_PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// `30s`, `15m`, `72h`, or `7d`. Bare digits are seconds.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (digits, unit) = s.split_at(split);
    let n: u64 = digits.parse().ok()?;
    let secs = match unit.trim() {
        "" | "s" => n,
        "m" => n.checked_mul(60)?,
        "h" => n.checked_mul(60 * 60)?,
        "d" => n.checked_mul(24 * 60 * 60)?,
        _ => return None,
    };
    Some(Duration::from_secs(secs))
}

/// `tenant:token` entries separated by whitespace, commas, or line breaks. A `#` starts a comment to the end
/// of the line. Every entry must have both parts.
pub fn parse_credentials(text: &str) -> Result<Vec<Credential>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        for entry in line.split(|c: char| c.is_whitespace() || c == ',') {
            if entry.is_empty() {
                continue;
            }
            let Some((tenant, token)) = entry.split_once(':') else {
                return Err(format!(
                    "credential for tenant {:?} is not tenant:token",
                    entry.split(':').next().unwrap_or("")
                ));
            };
            if tenant.is_empty() || token.is_empty() {
                return Err(format!(
                    "credential for tenant {tenant:?} needs both a tenant and a token"
                ));
            }
            out.push(Credential::new(tenant, token));
        }
    }
    Ok(out)
}

/// Database settings from `MELT_DB_*`, the same keys `melt migrate` reads.
pub fn db_options(config: &Config) -> Result<ConnectOptions, String> {
    let get = |k: &str| config.require(k).map_err(|e| e.to_string());
    Ok(ConnectOptions {
        host: get("MELT_DB_HOST")?.to_string(),
        port: config
            .parse("MELT_DB_PORT", "port number")
            .map_err(|e| e.to_string())?,
        user: get("MELT_DB_USER")?.to_string(),
        password: Redacted::new(get("MELT_DB_PASSWORD")?.to_string()),
        database: get("MELT_DB_NAME")?.to_string(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    })
}

#[derive(Debug)]
pub struct CollectorConfig {
    pub listen: SocketAddr,
    pub receiver: ReceiverConfig,
    pub db: ConnectOptions,
    pub pool: usize,
    pub retention: Duration,
    pub prune_interval: Duration,
}

impl CollectorConfig {
    /// Read and check every setting. `read_file` reads [`CREDENTIALS_FILE_KEY`] when it is set. Every problem
    /// is reported at once, so one restart fixes them all.
    pub fn from_config(
        config: &Config,
        read_file: &dyn Fn(&str) -> Result<String, String>,
    ) -> Result<CollectorConfig, String> {
        let mut problems = Vec::new();
        let listen = match config.require(LISTEN_KEY) {
            Ok(v) => v.parse::<SocketAddr>().map_err(|_| {
                problems.push(format!("{LISTEN_KEY} must be host:port"));
            }),
            Err(_) => Ok(DEFAULT_LISTEN.parse().expect("static address")),
        };
        let mut credentials = Vec::new();
        let mut any_source = false;
        if let Ok(text) = config.require(CREDENTIALS_KEY) {
            any_source = true;
            match parse_credentials(text) {
                Ok(c) => credentials.extend(c),
                Err(e) => problems.push(format!("{CREDENTIALS_KEY}: {e}")),
            }
        }
        if let Ok(path) = config.require(CREDENTIALS_FILE_KEY) {
            any_source = true;
            match read_file(path).and_then(|t| parse_credentials(&t)) {
                Ok(c) => credentials.extend(c),
                Err(e) => problems.push(format!("{CREDENTIALS_FILE_KEY}: {e}")),
            }
        }
        if !any_source {
            problems.push(format!(
                "{CREDENTIALS_KEY} or {CREDENTIALS_FILE_KEY} is required"
            ));
        }
        let mut receiver = ReceiverConfig::new(credentials);
        if let Ok(n) = config.require(MAX_BODY_KEY) {
            match n.parse::<usize>() {
                Ok(n) => receiver.max_body_bytes = n,
                Err(_) => problems.push(format!("{MAX_BODY_KEY} must be a byte count")),
            }
        }
        if let Ok(n) = config.require(WORKERS_KEY) {
            match n.parse::<usize>() {
                Ok(n) => receiver.workers = n,
                Err(_) => problems.push(format!("{WORKERS_KEY} must be a thread count")),
            }
        }
        if any_source {
            for p in receiver.problems() {
                problems.push(format!("credentials: {p}"));
            }
        }
        let pool = match config.require(POOL_KEY) {
            Ok(n) => n
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .unwrap_or_else(|| {
                    problems.push(format!(
                        "{POOL_KEY} must be a connection count of at least 1"
                    ));
                    1
                }),
            Err(_) => 4,
        };
        let retention = match config.require(RETENTION_KEY) {
            Ok(v) => match parse_duration(v) {
                Some(d) if d < MIN_RETENTION => {
                    problems.push(format!(
                        "{RETENTION_KEY} must be at least {}s",
                        MIN_RETENTION.as_secs()
                    ));
                    d
                }
                Some(d) if d > MAX_RETENTION => {
                    problems.push(format!(
                        "{RETENTION_KEY} must be at most {}d",
                        MAX_RETENTION.as_secs() / 86_400
                    ));
                    d
                }
                Some(d) => d,
                None => {
                    problems.push(format!(
                        "{RETENTION_KEY} must be a duration such as 72h or 7d"
                    ));
                    MIN_RETENTION
                }
            },
            Err(_) => {
                problems.push(format!(
                    "{RETENTION_KEY} is required: telemetry retention must be bounded"
                ));
                MIN_RETENTION
            }
        };
        let prune_interval = match config.require(PRUNE_INTERVAL_KEY) {
            Ok(v) => match parse_duration(v) {
                Some(d) if d < MIN_PRUNE_INTERVAL => {
                    problems.push(format!("{PRUNE_INTERVAL_KEY} must be at least 1s"));
                    d
                }
                Some(d) => d,
                None => {
                    problems.push(format!(
                        "{PRUNE_INTERVAL_KEY} must be a duration such as 60s"
                    ));
                    DEFAULT_PRUNE_INTERVAL
                }
            },
            Err(_) => DEFAULT_PRUNE_INTERVAL.min(retention),
        };
        if prune_interval > retention {
            problems.push(format!(
                "{PRUNE_INTERVAL_KEY} must not be longer than {RETENTION_KEY}"
            ));
        }
        let db = db_options(config).map_err(|e| problems.push(e));
        match (listen, db) {
            (Ok(listen), Ok(db)) if problems.is_empty() => Ok(CollectorConfig {
                listen,
                receiver,
                db,
                pool,
                retention,
                prune_interval,
            }),
            _ => Err(problems.join("; ")),
        }
    }
}

/// Run the `episodes` DDL and grant the app role as the admin. Idempotent.
pub fn seed(admin: &ConnectOptions, app_role: &str) -> Result<(), PgError> {
    let mut conn = Connection::connect(admin)?;
    crate::store::apply(&mut conn, app_role)
}

fn now_unix_nano() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The cut-off for a retention window ending now.
pub fn cutoff(retention: Duration) -> i64 {
    now_unix_nano().saturating_sub(i64::try_from(retention.as_nanos()).unwrap_or(i64::MAX))
}

/// A running collector. Dropping it stops the receiver and the prune thread.
pub struct Collector {
    server: Server,
    store: Store,
    retention: Duration,
    stop: Option<Sender<()>>,
    pruner: Option<JoinHandle<()>>,
}

impl Collector {
    /// Bind, prove the database with one prune, serve, and start the prune thread. `on_prune` sees the
    /// result of every prune, including the first.
    pub fn start(
        cfg: CollectorConfig,
        on_prune: impl Fn(Result<Written, StoreError>) + Send + 'static,
    ) -> Result<Collector, String> {
        let listener = TcpListener::bind(cfg.listen)
            .map_err(|e| format!("cannot listen on {}: {e}", cfg.listen))?;
        let pool = Pool::new(cfg.db, cfg.pool);
        let store = Store::new(pool.clone());
        let first = store.prune_before(cutoff(cfg.retention));
        if let Err(e) = &first {
            return Err(format!("database is not usable: {e}"));
        }
        on_prune(first);
        let receiver = Receiver::new(Store::new(pool).inner, cfg.receiver)?;
        let server = receiver.serve(listener)?;
        let (stop, stopped) = mpsc::channel::<()>();
        let pruner_store = Store::new(store_pool(&store));
        let (retention, interval) = (cfg.retention, cfg.prune_interval);
        let pruner = std::thread::spawn(move || loop {
            match stopped.recv_timeout(interval) {
                Err(RecvTimeoutError::Timeout) => {
                    on_prune(pruner_store.prune_before(cutoff(retention)))
                }
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            }
        });
        Ok(Collector {
            server,
            store,
            retention,
            stop: Some(stop),
            pruner: Some(pruner),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.server.addr()
    }

    /// `http://host:port`, for an OTLP/HTTP exporter's endpoint.
    pub fn endpoint(&self) -> String {
        self.server.endpoint()
    }

    pub fn retention(&self) -> Duration {
        self.retention
    }

    /// Prune now, outside the schedule.
    pub fn prune_now(&self) -> Result<Written, StoreError> {
        self.store.prune_before(cutoff(self.retention))
    }
}

fn store_pool(store: &Store) -> Pool {
    store.pool.clone()
}

impl std::fmt::Debug for Collector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collector")
            .field("addr", &self.server.addr())
            .field("retention", &self.retention)
            .finish()
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.pruner.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Vec<(&'static str, String)> {
        vec![
            ("MELT_DB_HOST", "127.0.0.1".into()),
            ("MELT_DB_PORT", "6543".into()),
            ("MELT_DB_USER", "app_rw".into()),
            ("MELT_DB_PASSWORD", "pw".into()),
            ("MELT_DB_NAME", "superfield_app".into()),
            (CREDENTIALS_KEY, "loop-dev:abc".into()),
            (RETENTION_KEY, "72h".into()),
        ]
    }

    fn no_file(_: &str) -> Result<String, String> {
        Err("no file".into())
    }

    fn check(pairs: Vec<(&'static str, String)>) -> Result<CollectorConfig, String> {
        CollectorConfig::from_config(&Config::from_pairs(pairs), &no_file)
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("15m"), Some(Duration::from_secs(900)));
        assert_eq!(parse_duration("72h"), Some(Duration::from_secs(259_200)));
        assert_eq!(parse_duration("7d"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_duration("9"), Some(Duration::from_secs(9)));
        assert_eq!(parse_duration(" 2 d "), Some(Duration::from_secs(172_800)));
        assert_eq!(parse_duration("1w"), None);
        assert_eq!(parse_duration("h"), None);
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("99999999999999999999d"), None);
    }

    #[test]
    fn credentials_parse_from_text() {
        let got =
            parse_credentials("loop-dev:abc, loop-ci:def\n# comment\nflowd:ghi # trailing\n\n")
                .unwrap();
        assert_eq!(
            got,
            vec![
                Credential::new("loop-dev", "abc"),
                Credential::new("loop-ci", "def"),
                Credential::new("flowd", "ghi"),
            ]
        );
        assert!(parse_credentials("loop-dev")
            .unwrap_err()
            .contains("tenant:token"));
        assert!(parse_credentials("loop-dev:").unwrap_err().contains("both"));
        assert!(parse_credentials(":abc").unwrap_err().contains("both"));
        assert_eq!(parse_credentials("").unwrap(), vec![]);
    }

    #[test]
    fn a_full_configuration_is_accepted_with_defaults() {
        let cfg = check(base()).unwrap();
        assert_eq!(cfg.listen, DEFAULT_LISTEN.parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.retention, Duration::from_secs(72 * 3600));
        assert_eq!(cfg.prune_interval, DEFAULT_PRUNE_INTERVAL);
        assert_eq!(cfg.pool, 4);
        assert_eq!(
            cfg.receiver.max_body_bytes,
            anomaly::receiver::DEFAULT_MAX_BODY
        );
        assert_eq!(
            cfg.receiver.credentials,
            vec![Credential::new("loop-dev", "abc")]
        );
    }

    #[test]
    fn retention_is_required_and_bounded() {
        let mut pairs = base();
        pairs.retain(|(k, _)| *k != RETENTION_KEY);
        let e = check(pairs).unwrap_err();
        assert!(e.contains("retention must be bounded"), "{e}");
        let mut pairs = base();
        pairs.push((RETENTION_KEY, "91d".into()));
        let e = check(pairs).unwrap_err();
        assert!(e.contains("at most 90d"), "{e}");
        let mut pairs = base();
        pairs.push((RETENTION_KEY, "30s".into()));
        assert!(check(pairs).unwrap_err().contains("at least 60s"));
        let mut pairs = base();
        pairs.push((RETENTION_KEY, "forever".into()));
        assert!(check(pairs).unwrap_err().contains("duration such as"));
        let mut pairs = base();
        pairs.push((RETENTION_KEY, "90d".into()));
        assert!(check(pairs).is_ok());
    }

    #[test]
    fn prune_interval_never_exceeds_retention() {
        let mut pairs = base();
        pairs.push((RETENTION_KEY, "2m".into()));
        pairs.push((PRUNE_INTERVAL_KEY, "3m".into()));
        assert!(check(pairs).unwrap_err().contains("must not be longer"));
        let mut pairs = base();
        pairs.push((RETENTION_KEY, "60s".into()));
        assert_eq!(
            check(pairs).unwrap().prune_interval,
            Duration::from_secs(60)
        );
        let mut pairs = base();
        pairs.push((PRUNE_INTERVAL_KEY, "0s".into()));
        assert!(check(pairs).unwrap_err().contains("at least 1s"));
    }

    #[test]
    fn credentials_come_from_env_or_file_and_are_checked() {
        let mut pairs = base();
        pairs.retain(|(k, _)| *k != CREDENTIALS_KEY);
        let e = check(pairs.clone()).unwrap_err();
        assert!(e.contains("is required"), "{e}");
        pairs.push((CREDENTIALS_FILE_KEY, "/run/secrets/collector".into()));
        let read = |path: &str| {
            assert_eq!(path, "/run/secrets/collector");
            Ok("loop-ci:tok1\nloop-ci:tok2\n".to_string())
        };
        let cfg = CollectorConfig::from_config(&Config::from_pairs(pairs.clone()), &read).unwrap();
        assert_eq!(cfg.receiver.credentials.len(), 2);
        let e = CollectorConfig::from_config(&Config::from_pairs(pairs), &no_file).unwrap_err();
        assert!(e.contains("no file"), "{e}");
        let mut pairs = base();
        pairs.push((CREDENTIALS_KEY, "a:same b:same".into()));
        assert!(check(pairs).unwrap_err().contains("exactly one tenant"));
        let mut pairs = base();
        pairs.push((CREDENTIALS_KEY, "bad entry".into()));
        assert!(check(pairs).unwrap_err().contains("tenant:token"));
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        let mut pairs = base();
        pairs.push((LISTEN_KEY, "nowhere".into()));
        pairs.push((RETENTION_KEY, "1y".into()));
        pairs.push((POOL_KEY, "0".into()));
        pairs.push((WORKERS_KEY, "many".into()));
        pairs.push((MAX_BODY_KEY, "big".into()));
        pairs.retain(|(k, _)| *k != "MELT_DB_PASSWORD");
        let e = check(pairs).unwrap_err();
        for expected in [
            LISTEN_KEY,
            RETENTION_KEY,
            POOL_KEY,
            WORKERS_KEY,
            MAX_BODY_KEY,
            "MELT_DB_PASSWORD",
        ] {
            assert!(e.contains(expected), "{expected} missing from {e}");
        }
    }

    #[test]
    fn cutoff_is_now_minus_retention() {
        let before = now_unix_nano();
        let cut = cutoff(Duration::from_secs(60));
        assert!(cut <= before - 60_000_000_000 + 1_000_000_000);
        assert!(cut > before - 61_000_000_000 - 1_000_000_000);
    }
}
