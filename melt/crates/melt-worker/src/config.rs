//! Worker startup configuration. A worker has no database (blueprint WORKER-P-001, WORKER-X-009, TQ-C-008,
//! IMPL-WORKER-RS-011). If any database setting is present in its environment it refuses to start, so a
//! mis-wired deployment fails at once instead of quietly holding credentials it must never use.

use melt_core::{Config, ConfigError};

/// Every environment key that would give a process a database. A worker refuses to start if any is set.
pub const DATABASE_KEYS: &[&str] = &[
    "DATABASE_URL",
    "DB_URL",
    "POSTGRES_URL",
    "POSTGRESQL_URL",
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGDATABASE",
    "PGSERVICE",
    "PGSSLMODE",
    "POSTGRES_PASSWORD",
    "POSTGRES_USER",
    "POSTGRES_DB",
    "POSTGRES_HOST",
    "MYSQL_URL",
    "MONGODB_URI",
    "REDIS_URL",
];

/// How a handler's `put_payload` retries a transient failure, such as an API server restart mid-stream. Each retry
/// resends the whole payload from byte zero under the same claim token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadRetry {
    /// Attempts in all, the first included. `MELT_PAYLOAD_ATTEMPTS`, 1 to 20, default 5.
    pub attempts: u32,
    /// Wait before the first retry. It doubles per retry, up to 5 s. `MELT_PAYLOAD_BACKOFF_MS`, 10 to 60000,
    /// default 250.
    pub first_backoff_ms: u64,
}

impl Default for PayloadRetry {
    fn default() -> Self {
        PayloadRetry {
            attempts: 5,
            first_backoff_ms: 250,
        }
    }
}

impl PayloadRetry {
    pub fn from_config(c: &Config) -> Result<PayloadRetry, ConfigError> {
        let attempts: u32 = c.parse_or("MELT_PAYLOAD_ATTEMPTS", "number from 1 to 20", 5)?;
        if !(1..=20).contains(&attempts) {
            return Err(ConfigError::Invalid {
                key: "MELT_PAYLOAD_ATTEMPTS".into(),
                expected: "number from 1 to 20",
            });
        }
        let first_backoff_ms: u64 = c.parse_or(
            "MELT_PAYLOAD_BACKOFF_MS",
            "milliseconds from 10 to 60000",
            250,
        )?;
        if !(10..=60_000).contains(&first_backoff_ms) {
            return Err(ConfigError::Invalid {
                key: "MELT_PAYLOAD_BACKOFF_MS".into(),
                expected: "milliseconds from 10 to 60000",
            });
        }
        Ok(PayloadRetry {
            attempts,
            first_backoff_ms,
        })
    }
}

pub const DEFAULT_CONCURRENCY: usize = 4;
pub const MAX_CONCURRENCY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerConfig {
    pub agent_type: String,
    pub worker_id: String,
    /// The most tasks in flight at once. The semaphore behind it is not optional (IMPL-TQ-RS-012).
    pub max_concurrent: usize,
    /// How long a claim lasts before a heartbeat must extend it.
    pub claim_secs: u32,
    /// How long shutdown waits for in-flight tasks.
    pub drain_secs: u32,
    /// How long to wait between polls when the queue is empty.
    pub poll_ms: u64,
    /// Immutable ID of this start of the replica. Set by the scheduler. When present the worker registers,
    /// reports activity and claims as that incarnation. When absent it runs as the legacy polling worker.
    pub incarnation: Option<String>,
    /// How often a registered worker reports its activity.
    pub report_ms: u64,
}

impl WorkerConfig {
    /// Read the worker's settings. Fails if a database key is present or a value is out of range.
    pub fn from_config(c: &Config) -> Result<WorkerConfig, ConfigError> {
        c.forbid(DATABASE_KEYS)?;
        let agent_type = c.require("MELT_AGENT_TYPE")?.to_string();
        let worker_id = c.require("MELT_WORKER_ID")?.to_string();
        if agent_type.is_empty()
            || agent_type.len() > 40
            || !agent_type
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(ConfigError::Invalid {
                key: "MELT_AGENT_TYPE".into(),
                expected: "1 to 40 lowercase letters, digits, or underscores",
            });
        }
        if worker_id.is_empty() || worker_id.len() > 128 || worker_id.chars().any(char::is_control)
        {
            return Err(ConfigError::Invalid {
                key: "MELT_WORKER_ID".into(),
                expected: "1 to 128 printable characters",
            });
        }
        let max_concurrent: usize = c.parse_or(
            "MAX_CONCURRENT_TASKS",
            "number from 1 to 64",
            DEFAULT_CONCURRENCY,
        )?;
        if !(1..=MAX_CONCURRENCY).contains(&max_concurrent) {
            return Err(ConfigError::Invalid {
                key: "MAX_CONCURRENT_TASKS".into(),
                expected: "number from 1 to 64",
            });
        }
        let claim_secs: u32 = c.parse_or("MELT_CLAIM_SECS", "seconds from 5 to 3600", 300)?;
        let drain_secs: u32 = c.parse_or("MELT_DRAIN_SECS", "seconds from 0 to 600", 30)?;
        let poll_ms: u64 = c.parse_or("MELT_POLL_MS", "milliseconds from 50 to 60000", 2000)?;
        let report_ms: u64 = c.parse_or("MELT_REPORT_MS", "milliseconds from 50 to 60000", 5000)?;
        if !(50..=60_000).contains(&report_ms) {
            return Err(ConfigError::Invalid {
                key: "MELT_REPORT_MS".into(),
                expected: "milliseconds from 50 to 60000",
            });
        }
        let incarnation = match c.require("MELT_INCARNATION_ID") {
            Err(ConfigError::Missing(_)) => None,
            Err(e) => return Err(e),
            Ok(v) if v.len() <= 128 && !v.chars().any(char::is_control) => Some(v.to_string()),
            Ok(_) => {
                return Err(ConfigError::Invalid {
                    key: "MELT_INCARNATION_ID".into(),
                    expected: "1 to 128 printable characters",
                })
            }
        };
        if !(5..=3600).contains(&claim_secs) {
            return Err(ConfigError::Invalid {
                key: "MELT_CLAIM_SECS".into(),
                expected: "seconds from 5 to 3600",
            });
        }
        if drain_secs > 600 {
            return Err(ConfigError::Invalid {
                key: "MELT_DRAIN_SECS".into(),
                expected: "seconds from 0 to 600",
            });
        }
        if !(50..=60_000).contains(&poll_ms) {
            return Err(ConfigError::Invalid {
                key: "MELT_POLL_MS".into(),
                expected: "milliseconds from 50 to 60000",
            });
        }
        Ok(WorkerConfig {
            agent_type,
            worker_id,
            max_concurrent,
            claim_secs,
            drain_secs,
            poll_ms,
            incarnation,
            report_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Vec<(&'static str, &'static str)> {
        vec![("MELT_AGENT_TYPE", "coder"), ("MELT_WORKER_ID", "w-1")]
    }

    #[test]
    fn a_clean_environment_gives_the_defaults() {
        let c = WorkerConfig::from_config(&Config::from_pairs(base())).unwrap();
        assert_eq!(
            (
                c.agent_type.as_str(),
                c.max_concurrent,
                c.claim_secs,
                c.drain_secs,
                c.poll_ms
            ),
            ("coder", 4, 300, 30, 2000)
        );
        assert_eq!((c.incarnation, c.report_ms), (None, 5000));
    }

    #[test]
    fn invalid_worker_identity_fails_at_startup() {
        for (key, value) in [
            ("MELT_AGENT_TYPE", "Coder"),
            ("MELT_AGENT_TYPE", ""),
            ("MELT_WORKER_ID", ""),
            ("MELT_WORKER_ID", "worker\0other"),
        ] {
            let mut pairs = base();
            pairs.retain(|(k, _)| *k != key);
            pairs.push((key, value));
            assert!(
                WorkerConfig::from_config(&Config::from_pairs(pairs)).is_err(),
                "{key}={value:?}"
            );
        }
    }

    #[test]
    fn every_database_key_stops_startup() {
        for key in DATABASE_KEYS {
            let mut pairs = base();
            pairs.push((key, "anything"));
            let e = WorkerConfig::from_config(&Config::from_pairs(pairs)).unwrap_err();
            assert_eq!(e, ConfigError::Forbidden((*key).to_string()), "{key}");
        }
    }

    #[test]
    fn even_an_empty_database_key_is_refused() {
        let mut pairs = base();
        pairs.push(("DATABASE_URL", ""));
        assert!(matches!(
            WorkerConfig::from_config(&Config::from_pairs(pairs)),
            Err(ConfigError::Forbidden(_))
        ));
    }

    #[test]
    fn required_keys_and_ranges_are_enforced() {
        assert!(matches!(
            WorkerConfig::from_config(&Config::from_pairs([("MELT_WORKER_ID", "w")])),
            Err(ConfigError::Missing(_))
        ));
        assert!(matches!(
            WorkerConfig::from_config(&Config::from_pairs([("MELT_AGENT_TYPE", "a")])),
            Err(ConfigError::Missing(_))
        ));
        for (key, bad) in [
            ("MAX_CONCURRENT_TASKS", "0"),
            ("MAX_CONCURRENT_TASKS", "65"),
            ("MAX_CONCURRENT_TASKS", "x"),
            ("MELT_CLAIM_SECS", "4"),
            ("MELT_DRAIN_SECS", "601"),
            ("MELT_POLL_MS", "10"),
            ("MELT_REPORT_MS", "49"),
            ("MELT_INCARNATION_ID", "inc\0x"),
        ] {
            let mut pairs = base();
            pairs.push((key, bad));
            assert!(
                WorkerConfig::from_config(&Config::from_pairs(pairs)).is_err(),
                "{key}={bad}"
            );
        }
        let mut pairs = base();
        pairs.push(("MAX_CONCURRENT_TASKS", "1"));
        assert_eq!(
            WorkerConfig::from_config(&Config::from_pairs(pairs))
                .unwrap()
                .max_concurrent,
            1
        );
    }

    #[test]
    fn payload_retry_reads_its_keys_and_ranges() {
        assert_eq!(
            PayloadRetry::from_config(&Config::from_pairs(base())).unwrap(),
            PayloadRetry::default()
        );
        let mut pairs = base();
        pairs.push(("MELT_PAYLOAD_ATTEMPTS", "8"));
        pairs.push(("MELT_PAYLOAD_BACKOFF_MS", "100"));
        assert_eq!(
            PayloadRetry::from_config(&Config::from_pairs(pairs)).unwrap(),
            PayloadRetry {
                attempts: 8,
                first_backoff_ms: 100
            }
        );
        for (key, bad) in [
            ("MELT_PAYLOAD_ATTEMPTS", "0"),
            ("MELT_PAYLOAD_ATTEMPTS", "21"),
            ("MELT_PAYLOAD_BACKOFF_MS", "9"),
        ] {
            let mut pairs = base();
            pairs.push((key, bad));
            assert!(
                PayloadRetry::from_config(&Config::from_pairs(pairs)).is_err(),
                "{key}={bad}"
            );
        }
    }

    #[test]
    fn an_incarnation_id_turns_registration_on() {
        let mut pairs = base();
        pairs.push(("MELT_INCARNATION_ID", "0a1b-2c3d"));
        pairs.push(("MELT_REPORT_MS", "250"));
        let c = WorkerConfig::from_config(&Config::from_pairs(pairs)).unwrap();
        assert_eq!(c.incarnation.as_deref(), Some("0a1b-2c3d"));
        assert_eq!(c.report_ms, 250);
    }
}
