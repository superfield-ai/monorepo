//! `ConnectOptions` from a `melt_core::Config`, so every command that opens the database reads the same keys.
//!
//! A database password always comes from a credential manager, and CCSD is Superfield's own (owner decisions of
//! 6 November 2026, `docs/decisions.md`). So there are two modes, chosen by `MELT_DB_CREDENTIALS`:
//!
//! - `ccsd-broker`, the default when the key is unset. `MELT_DB_HOST` is the CCSD Postgres broker's socket directory
//!   and `MELT_DB_PORT` the number in its socket name, `.s.PGSQL.<n>`. The options hold no password: the broker
//!   authenticates to Postgres for the workload (ccsd ADR 0013). `MELT_DB_PASSWORD` is refused by name.
//! - `ccsd-env-lower-security`, the explicit lower-security opt-in. CCSD sets `MELT_DB_PASSWORD` in the workload's
//!   environment at activation (ccsd ADR 0012, "Environment delivery"), and the options carry it. The workload then
//!   holds the password.
//!
//! `MELT_DB_PASSWORD_FILE` is refused by name in both modes: a password never comes from a file. A missing key is
//! refused by name, in the order of `CONFIG_KEYS`. An empty value counts as missing, the rule `Config::require` keeps.
//! `MELT_DB_USER` and `MELT_DB_NAME` may take a caller's default, used only when the key is unset. No error names a
//! password value. Design: `docs/design/pg.md`, "Connection settings".

use crate::conn::{is_local, ConnectOptions};
use melt_core::{Config, Redacted};

/// Every key `ConnectOptions::from_config` reads. A caller that builds its `Config` from something other than the
/// whole process environment copies these keys into it. `MELT_DB_PASSWORD_FILE` is here so that it is seen and
/// refused, never so that it is read.
pub const CONFIG_KEYS: [&str; 7] = [
    "MELT_DB_CREDENTIALS",
    "MELT_DB_HOST",
    "MELT_DB_PORT",
    "MELT_DB_USER",
    "MELT_DB_PASSWORD",
    "MELT_DB_PASSWORD_FILE",
    "MELT_DB_NAME",
];

/// Where the database credential comes from. Both modes are CCSD's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMode {
    /// The CCSD Postgres broker's local socket. The workload holds no password. The default.
    Broker,
    /// The password CCSD set in the environment at activation. Lower security: the workload holds it.
    Environment,
}

impl CredentialMode {
    /// The `MELT_DB_CREDENTIALS` value of the default mode.
    pub const BROKER: &'static str = "ccsd-broker";
    /// The `MELT_DB_CREDENTIALS` value of the opt-in. The name says it is the lower-security mode.
    pub const ENVIRONMENT: &'static str = "ccsd-env-lower-security";

    /// Read `MELT_DB_CREDENTIALS`. Unset or empty is the broker.
    pub fn from_config(config: &Config) -> Result<CredentialMode, String> {
        match config.require("MELT_DB_CREDENTIALS").ok() {
            None => Ok(CredentialMode::Broker),
            Some(Self::BROKER) => Ok(CredentialMode::Broker),
            Some(Self::ENVIRONMENT) => Ok(CredentialMode::Environment),
            Some(other) => Err(format!(
                "MELT_DB_CREDENTIALS must be {} or {}, not {other}",
                Self::BROKER,
                Self::ENVIRONMENT
            )),
        }
    }

    /// True for the opt-in, where the workload holds the password.
    pub fn is_lower_security(self) -> bool {
        self == CredentialMode::Environment
    }

    /// One line for an operator: the mode and what it exposes. Never a secret.
    pub fn describe(self) -> &'static str {
        match self {
            CredentialMode::Broker => {
                "ccsd-broker: the CCSD Postgres broker's local socket, and this process holds no password"
            }
            CredentialMode::Environment => {
                "ccsd-env-lower-security: lower security, the password CCSD set in this process's environment"
            }
        }
    }
}

/// A caller's defaults for `MELT_DB_USER` and `MELT_DB_NAME`, used only when the key is unset or empty.
#[derive(Debug, Clone, Copy, Default)]
pub struct DbDefaults<'a> {
    pub user: Option<&'a str>,
    pub database: Option<&'a str>,
}

impl ConnectOptions {
    /// Build the options from `config` with no defaults. `timeout` and `statement_timeout` are `None`. The caller sets
    /// them. The error names the key at fault.
    pub fn from_config(config: &Config) -> Result<ConnectOptions, String> {
        ConnectOptions::from_config_with_defaults(config, DbDefaults::default())
    }

    /// `from_config` with the caller's defaults for the user and the database.
    pub fn from_config_with_defaults(
        config: &Config,
        defaults: DbDefaults<'_>,
    ) -> Result<ConnectOptions, String> {
        // A file never carries a password. Refused even when empty, so a stale deploy setting is seen.
        if config.forbid(&["MELT_DB_PASSWORD_FILE"]).is_err() {
            return Err(
                "MELT_DB_PASSWORD_FILE is refused: a database password never comes from a file. \
                 It comes from CCSD, through its Postgres broker or, as a lower-security opt-in, \
                 MELT_DB_CREDENTIALS=ccsd-env-lower-security"
                    .into(),
            );
        }
        let mode = CredentialMode::from_config(config)?;
        if mode == CredentialMode::Broker && config.forbid(&["MELT_DB_PASSWORD"]).is_err() {
            return Err(format!(
                "MELT_DB_PASSWORD is refused unless MELT_DB_CREDENTIALS={}: by default the CCSD Postgres broker \
                 holds the password and this process holds none",
                CredentialMode::ENVIRONMENT
            ));
        }
        let get = |k: &str| {
            config
                .require(k)
                .map(str::to_string)
                .map_err(|_| format!("{k} is not set"))
        };
        let or_default = |k: &str, d: Option<&str>| match (config.require(k).ok(), d) {
            (Some(v), _) => Ok(v.to_string()),
            (None, Some(d)) if !d.is_empty() => Ok(d.to_string()),
            _ => Err(format!("{k} is not set")),
        };
        // The order of CONFIG_KEYS, so a missing setting is named in a stable order.
        let host = match (mode, config.require("MELT_DB_HOST").ok()) {
            (CredentialMode::Broker, None) => {
                return Err("MELT_DB_HOST is not set: name the CCSD Postgres broker's socket directory".into())
            }
            (CredentialMode::Broker, Some(h)) if !is_local(h) => {
                return Err(format!(
                    "MELT_DB_HOST must be the CCSD Postgres broker's socket directory, an absolute path, not {h}: \
                     only MELT_DB_CREDENTIALS={} connects to a server with a password",
                    CredentialMode::ENVIRONMENT
                ))
            }
            (_, Some(h)) => h.to_string(),
            (CredentialMode::Environment, None) => return Err("MELT_DB_HOST is not set".into()),
        };
        let port = get("MELT_DB_PORT")?
            .parse()
            .map_err(|_| "MELT_DB_PORT is not a port number".to_string())?;
        let user = or_default("MELT_DB_USER", defaults.user)?;
        let password = match mode {
            CredentialMode::Broker => String::new(),
            CredentialMode::Environment => get("MELT_DB_PASSWORD").map_err(|e| {
                format!(
                    "{e}: with MELT_DB_CREDENTIALS={} CCSD sets it at activation",
                    CredentialMode::ENVIRONMENT
                )
            })?,
        };
        let database = or_default("MELT_DB_NAME", defaults.database)?;
        Ok(ConnectOptions {
            host,
            port,
            user,
            password: Redacted::new(password),
            database,
            timeout: None,
            statement_timeout: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENV_MODE: (&str, &str) = ("MELT_DB_CREDENTIALS", CredentialMode::ENVIRONMENT);

    /// The default mode: the broker's socket directory and number, no password.
    fn broker() -> Vec<(&'static str, &'static str)> {
        vec![
            ("MELT_DB_HOST", "/run/ccsd/pg"),
            ("MELT_DB_PORT", "6544"),
            ("MELT_DB_USER", "app_rw"),
            ("MELT_DB_NAME", "appdb"),
        ]
    }

    /// The opt-in: a server address and the password CCSD set.
    fn env_mode() -> Vec<(&'static str, &'static str)> {
        vec![
            ENV_MODE,
            ("MELT_DB_HOST", "db.internal"),
            ("MELT_DB_PORT", "6001"),
            ("MELT_DB_USER", "app_admin"),
            ("MELT_DB_PASSWORD", "set-by-ccsd"),
            ("MELT_DB_NAME", "appdb"),
        ]
    }

    fn with(
        mut pairs: Vec<(&'static str, &'static str)>,
        extra: &[(&'static str, &'static str)],
    ) -> Config {
        pairs.extend_from_slice(extra);
        Config::from_pairs(pairs)
    }

    fn without(pairs: Vec<(&'static str, &'static str)>, key: &str) -> Config {
        Config::from_pairs(pairs.into_iter().filter(|(k, _)| *k != key))
    }

    #[test]
    fn the_broker_is_the_default_and_holds_no_password() {
        let o = ConnectOptions::from_config(&Config::from_pairs(broker())).unwrap();
        assert_eq!(o.host, "/run/ccsd/pg");
        assert_eq!(o.port, 6544);
        assert_eq!(o.user, "app_rw");
        assert_eq!(o.password.expose(), "");
        assert_eq!(o.database, "appdb");
        assert_eq!(o.timeout, None);
        assert_eq!(o.statement_timeout, None);
        // Naming the default explicitly is the same.
        let named = with(broker(), &[("MELT_DB_CREDENTIALS", CredentialMode::BROKER)]);
        assert_eq!(
            ConnectOptions::from_config(&named)
                .unwrap()
                .password
                .expose(),
            ""
        );
        assert_eq!(
            CredentialMode::from_config(&named),
            Ok(CredentialMode::Broker)
        );
        assert!(!CredentialMode::Broker.is_lower_security());
    }

    #[test]
    fn the_opt_in_reads_the_password_ccsd_set_and_says_it_is_lower_security() {
        let config = Config::from_pairs(env_mode());
        let o = ConnectOptions::from_config(&config).unwrap();
        assert_eq!(o.host, "db.internal");
        assert_eq!(o.port, 6001);
        assert_eq!(o.user, "app_admin");
        assert_eq!(o.password.expose(), "set-by-ccsd");
        assert_eq!(o.database, "appdb");
        let mode = CredentialMode::from_config(&config).unwrap();
        assert_eq!(mode, CredentialMode::Environment);
        assert!(mode.is_lower_security());
        assert!(CredentialMode::ENVIRONMENT.contains("lower-security"));
        assert!(
            mode.describe().contains("lower security"),
            "{}",
            mode.describe()
        );
        // The opt-in with no password set: CCSD did not set it, and the error says who should have.
        let e = ConnectOptions::from_config(&without(env_mode(), "MELT_DB_PASSWORD")).unwrap_err();
        assert!(e.starts_with("MELT_DB_PASSWORD is not set: "), "{e}");
        assert!(e.contains("CCSD sets it at activation"), "{e}");
    }

    /// The defeat run of the test plan: read `MELT_DB_PASSWORD_FILE` again and this test fails.
    #[test]
    fn the_password_file_is_refused_by_name_in_both_modes() {
        for base in [broker(), env_mode()] {
            for value in ["/run/secrets/pgpass", ""] {
                let config = with(base.clone(), &[("MELT_DB_PASSWORD_FILE", value)]);
                let e = ConnectOptions::from_config(&config).unwrap_err();
                assert!(e.starts_with("MELT_DB_PASSWORD_FILE is refused"), "{e}");
                assert!(
                    !e.contains("pgpass"),
                    "the refusal names the key, not the path: {e}"
                );
            }
        }
    }

    #[test]
    fn the_password_variable_is_refused_by_name_unless_opted_in() {
        for value in ["hunter2", ""] {
            let config = with(broker(), &[("MELT_DB_PASSWORD", value)]);
            let e = ConnectOptions::from_config(&config).unwrap_err();
            assert!(e.starts_with("MELT_DB_PASSWORD is refused unless MELT_DB_CREDENTIALS=ccsd-env-lower-security"), "{e}");
            assert!(!e.contains("hunter2"), "{e}");
        }
        // Naming the broker explicitly refuses it too.
        let config = with(
            broker(),
            &[
                ("MELT_DB_CREDENTIALS", CredentialMode::BROKER),
                ("MELT_DB_PASSWORD", "hunter2"),
            ],
        );
        assert!(ConnectOptions::from_config(&config)
            .unwrap_err()
            .starts_with("MELT_DB_PASSWORD is refused"));
    }

    /// No credential manager configured: the broker's endpoint is missing, or is a server address.
    #[test]
    fn no_credential_manager_is_refused_by_name() {
        let e = ConnectOptions::from_config(&without(broker(), "MELT_DB_HOST")).unwrap_err();
        assert_eq!(
            e,
            "MELT_DB_HOST is not set: name the CCSD Postgres broker's socket directory"
        );
        let e = ConnectOptions::from_config(&Config::default()).unwrap_err();
        assert!(e.starts_with("MELT_DB_HOST is not set"), "{e}");
        // A TCP host in the default mode would reach Postgres with no credential manager at all.
        let mut pairs = broker();
        pairs[0].1 = "db.internal";
        let e = ConnectOptions::from_config(&Config::from_pairs(pairs)).unwrap_err();
        assert!(
            e.starts_with("MELT_DB_HOST must be the CCSD Postgres broker's socket directory"),
            "{e}"
        );
        // An unknown mode is refused by name.
        let e = ConnectOptions::from_config(&with(broker(), &[("MELT_DB_CREDENTIALS", "file")]))
            .unwrap_err();
        assert_eq!(
            e,
            "MELT_DB_CREDENTIALS must be ccsd-broker or ccsd-env-lower-security, not file"
        );
    }

    #[test]
    fn a_missing_key_is_refused_by_name_in_order() {
        for (base, keys) in [
            (
                broker(),
                vec![
                    "MELT_DB_HOST",
                    "MELT_DB_PORT",
                    "MELT_DB_USER",
                    "MELT_DB_NAME",
                ],
            ),
            (
                env_mode(),
                vec![
                    "MELT_DB_HOST",
                    "MELT_DB_PORT",
                    "MELT_DB_USER",
                    "MELT_DB_PASSWORD",
                    "MELT_DB_NAME",
                ],
            ),
        ] {
            for key in keys {
                let e = ConnectOptions::from_config(&without(base.clone(), key)).unwrap_err();
                assert!(e.starts_with(&format!("{key} is not set")), "{key}: {e}");
            }
        }
        // An empty value counts as missing.
        let mut pairs = env_mode();
        pairs[1].1 = "";
        let e = ConnectOptions::from_config(&Config::from_pairs(pairs)).unwrap_err();
        assert_eq!(e, "MELT_DB_HOST is not set");
        // With only the opt-in set, the first key is named.
        let e = ConnectOptions::from_config(&Config::from_pairs([ENV_MODE])).unwrap_err();
        assert_eq!(e, "MELT_DB_HOST is not set");
    }

    #[test]
    fn a_port_that_is_not_a_number_is_refused() {
        let mut pairs = broker();
        pairs[1].1 = "eighty";
        let e = ConnectOptions::from_config(&Config::from_pairs(pairs)).unwrap_err();
        assert_eq!(e, "MELT_DB_PORT is not a port number");
    }

    #[test]
    fn defaults_apply_only_when_the_key_is_unset() {
        let defaults = DbDefaults {
            user: Some("default_user"),
            database: Some("default_db"),
        };
        // Set keys win over the defaults.
        let o = ConnectOptions::from_config_with_defaults(&Config::from_pairs(broker()), defaults)
            .unwrap();
        assert_eq!((o.user.as_str(), o.database.as_str()), ("app_rw", "appdb"));
        // Unset or empty keys take them.
        let bare = Config::from_pairs([
            ("MELT_DB_HOST", "/run/ccsd/pg"),
            ("MELT_DB_PORT", "6544"),
            ("MELT_DB_USER", ""),
        ]);
        let o = ConnectOptions::from_config_with_defaults(&bare, defaults).unwrap();
        assert_eq!(
            (o.user.as_str(), o.database.as_str()),
            ("default_user", "default_db")
        );
        // A default never stands in for the host, the port or the password.
        let e =
            ConnectOptions::from_config_with_defaults(&without(broker(), "MELT_DB_PORT"), defaults)
                .unwrap_err();
        assert_eq!(e, "MELT_DB_PORT is not set");
        // Without defaults the keys are required.
        let e = ConnectOptions::from_config(&bare).unwrap_err();
        assert_eq!(e, "MELT_DB_USER is not set");
    }

    #[test]
    fn the_options_never_show_the_password() {
        let o = ConnectOptions::from_config(&Config::from_pairs(env_mode())).unwrap();
        assert!(!format!("{o:?}").contains("set-by-ccsd"));
    }
}
