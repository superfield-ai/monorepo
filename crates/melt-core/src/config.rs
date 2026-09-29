//! Config comes from the environment and fails fast at startup.
//! A missing or malformed key is an error before the service listens.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Missing(String),
    Invalid {
        key: String,
        expected: &'static str,
    },
    /// A key the service refuses to run with, such as a database URL in a worker.
    Forbidden(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Missing(k) => write!(f, "missing required key {k}"),
            ConfigError::Invalid { key, expected } => {
                write!(f, "key {key} is not a valid {expected}")
            }
            ConfigError::Forbidden(k) => write!(f, "key {k} must not be set for this service"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// A snapshot of configuration values. Built from the process env or a map in tests.
#[derive(Debug, Clone, Default)]
pub struct Config {
    values: HashMap<String, String>,
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            values: std::env::vars().collect(),
        }
    }

    pub fn from_pairs<K: Into<String>, V: Into<String>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Config {
            values: pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }

    pub fn require(&self, key: &str) -> Result<&str, ConfigError> {
        match self.values.get(key) {
            Some(v) if !v.is_empty() => Ok(v),
            _ => Err(ConfigError::Missing(key.to_string())),
        }
    }

    pub fn parse<T: FromStr>(&self, key: &str, expected: &'static str) -> Result<T, ConfigError> {
        self.require(key)?
            .parse()
            .map_err(|_| ConfigError::Invalid {
                key: key.to_string(),
                expected,
            })
    }

    pub fn parse_or<T: FromStr>(
        &self,
        key: &str,
        expected: &'static str,
        default: T,
    ) -> Result<T, ConfigError> {
        match self.values.get(key) {
            None => Ok(default),
            Some(_) => self.parse(key, expected),
        }
    }

    /// Fail if any of `keys` is set. Workers use this to refuse database settings.
    pub fn forbid(&self, keys: &[&str]) -> Result<(), ConfigError> {
        match keys.iter().find(|k| self.values.contains_key(**k)) {
            Some(k) => Err(ConfigError::Forbidden((*k).to_string())),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_key_fails() {
        let c = Config::from_pairs([("A", "1")]);
        assert_eq!(c.require("B"), Err(ConfigError::Missing("B".into())));
    }

    #[test]
    fn empty_value_counts_as_missing() {
        let c = Config::from_pairs([("A", "")]);
        assert!(c.require("A").is_err());
    }

    #[test]
    fn parse_reports_bad_value() {
        let c = Config::from_pairs([("PORT", "eighty")]);
        let e = c.parse::<u16>("PORT", "port number").unwrap_err();
        assert_eq!(
            e,
            ConfigError::Invalid {
                key: "PORT".into(),
                expected: "port number"
            }
        );
    }

    #[test]
    fn parse_or_uses_default_only_when_absent() {
        let c = Config::from_pairs([("N", "x")]);
        assert_eq!(c.parse_or::<u32>("M", "number", 4).unwrap(), 4);
        assert!(c.parse_or::<u32>("N", "number", 4).is_err());
    }

    #[test]
    fn forbid_rejects_database_keys() {
        let c = Config::from_pairs([("DATABASE_URL", "postgres://x")]);
        assert_eq!(
            c.forbid(&["PGHOST", "DATABASE_URL"]),
            Err(ConfigError::Forbidden("DATABASE_URL".into()))
        );
        assert!(Config::default().forbid(&["DATABASE_URL"]).is_ok());
    }
}
