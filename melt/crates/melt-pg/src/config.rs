//! `ConnectOptions` from a `melt_core::Config`, so every command that opens the database reads the same keys.
//!
//! The keys are `MELT_DB_HOST`, `MELT_DB_PORT`, `MELT_DB_USER`, `MELT_DB_PASSWORD`, and `MELT_DB_NAME`.
//! `MELT_DB_PASSWORD_FILE` names a file that holds the password instead. It wins when both are set. The password is
//! the file's first line, as `initdb --pwfile` reads it, so a trailing newline is not part of it. An unreadable file or
//! one with no password is an error, never a fall back to `MELT_DB_PASSWORD`. A missing key is refused by name, in the
//! order above. An empty value counts as missing, the rule `Config::require` keeps. Design: `docs/design/pg.md`.

use crate::conn::ConnectOptions;
use melt_core::{Config, Redacted};

/// Every key `ConnectOptions::from_config` reads. A caller that builds its `Config` from something other than the
/// whole process environment copies these keys into it.
pub const CONFIG_KEYS: [&str; 6] = [
    "MELT_DB_HOST",
    "MELT_DB_PORT",
    "MELT_DB_USER",
    "MELT_DB_PASSWORD",
    "MELT_DB_PASSWORD_FILE",
    "MELT_DB_NAME",
];

impl ConnectOptions {
    /// Build the options from `config`, reading `MELT_DB_PASSWORD_FILE` from disk. `timeout` and `statement_timeout`
    /// are `None`. The caller sets them. The error names the key at fault.
    pub fn from_config(config: &Config) -> Result<ConnectOptions, String> {
        ConnectOptions::from_config_with(config, &|p: &str| {
            std::fs::read_to_string(p).map_err(|e| format!("cannot read {p}: {e}"))
        })
    }

    /// `from_config` with `read` in place of the file system, so a test needs no file.
    pub fn from_config_with(
        config: &Config,
        read: &dyn Fn(&str) -> Result<String, String>,
    ) -> Result<ConnectOptions, String> {
        let get = |k: &str| {
            config
                .require(k)
                .map(str::to_string)
                .map_err(|_| format!("{k} is not set"))
        };
        // The same order as the fields below, so a missing setting is named in a stable order.
        let host = get("MELT_DB_HOST")?;
        let port = get("MELT_DB_PORT")?
            .parse()
            .map_err(|_| "MELT_DB_PORT is not a port number".to_string())?;
        let user = get("MELT_DB_USER")?;
        let password = match config.require("MELT_DB_PASSWORD_FILE").ok() {
            Some(path) => read(path)
                .map_err(|e| format!("MELT_DB_PASSWORD_FILE: {e}"))?
                .lines()
                .next()
                .filter(|l| !l.is_empty())
                .ok_or_else(|| format!("MELT_DB_PASSWORD_FILE: {path} holds no password"))?
                .to_string(),
            None => {
                get("MELT_DB_PASSWORD").map_err(|e| format!("{e} (or MELT_DB_PASSWORD_FILE)"))?
            }
        };
        Ok(ConnectOptions {
            host,
            port,
            user,
            password: Redacted::new(password),
            database: get("MELT_DB_NAME")?,
            timeout: None,
            statement_timeout: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Vec<(&'static str, &'static str)> {
        vec![
            ("MELT_DB_HOST", "db.internal"),
            ("MELT_DB_PORT", "6001"),
            ("MELT_DB_USER", "app_admin"),
            ("MELT_DB_PASSWORD", "from-env"),
            ("MELT_DB_NAME", "appdb"),
        ]
    }

    fn no_file(p: &str) -> Result<String, String> {
        Err(format!("cannot read {p}"))
    }

    fn without(key: &str) -> Config {
        Config::from_pairs(full().into_iter().filter(|(k, _)| *k != key))
    }

    #[test]
    fn each_key_lands_in_its_field() {
        let o = ConnectOptions::from_config_with(&Config::from_pairs(full()), &no_file).unwrap();
        assert_eq!(o.host, "db.internal");
        assert_eq!(o.port, 6001);
        assert_eq!(o.user, "app_admin");
        assert_eq!(o.password.expose(), "from-env");
        assert_eq!(o.database, "appdb");
        assert_eq!(o.timeout, None);
        assert_eq!(o.statement_timeout, None);
    }

    #[test]
    fn a_missing_key_is_refused_by_name() {
        for key in [
            "MELT_DB_HOST",
            "MELT_DB_PORT",
            "MELT_DB_USER",
            "MELT_DB_PASSWORD",
            "MELT_DB_NAME",
        ] {
            let e = ConnectOptions::from_config_with(&without(key), &no_file).unwrap_err();
            assert!(e.starts_with(&format!("{key} is not set")), "{key}: {e}");
        }
        let e =
            ConnectOptions::from_config_with(&without("MELT_DB_PASSWORD"), &no_file).unwrap_err();
        assert!(e.contains("MELT_DB_PASSWORD_FILE"), "{e}");
        // An empty value counts as missing.
        let mut pairs = full();
        pairs[0].1 = "";
        let e = ConnectOptions::from_config_with(&Config::from_pairs(pairs), &no_file).unwrap_err();
        assert_eq!(e, "MELT_DB_HOST is not set");
        // With nothing set, the first key is named.
        let e = ConnectOptions::from_config_with(&Config::default(), &no_file).unwrap_err();
        assert_eq!(e, "MELT_DB_HOST is not set");
    }

    #[test]
    fn a_port_that_is_not_a_number_is_refused() {
        let mut pairs = full();
        pairs[1].1 = "eighty";
        let e = ConnectOptions::from_config_with(&Config::from_pairs(pairs), &no_file).unwrap_err();
        assert_eq!(e, "MELT_DB_PORT is not a port number");
    }

    /// `MELT_DB_PASSWORD_FILE` wins over `MELT_DB_PASSWORD`, and its first line is the password.
    #[test]
    fn the_password_file_is_read_and_wins_over_the_variable() {
        let mut pairs = full();
        pairs.push(("MELT_DB_PASSWORD_FILE", "/run/secrets/pgpass"));
        let config = Config::from_pairs(pairs);
        let read = |p: &str| {
            assert_eq!(p, "/run/secrets/pgpass");
            Ok("from-file\nsecond line\n".to_string())
        };
        let o = ConnectOptions::from_config_with(&config, &read).unwrap();
        assert_eq!(o.password.expose(), "from-file");
        // The file alone is enough: MELT_DB_PASSWORD need not be set.
        let file_only = Config::from_pairs(
            full()
                .into_iter()
                .filter(|(k, _)| *k != "MELT_DB_PASSWORD")
                .chain([("MELT_DB_PASSWORD_FILE", "/run/secrets/pgpass")]),
        );
        let o = ConnectOptions::from_config_with(&file_only, &read).unwrap();
        assert_eq!(o.password.expose(), "from-file");
        // An unreadable or empty file is an error, never a fall back to the variable.
        let e = ConnectOptions::from_config_with(&config, &no_file).unwrap_err();
        assert!(e.starts_with("MELT_DB_PASSWORD_FILE: "), "{e}");
        let empty = |_: &str| Ok(String::new());
        let e = ConnectOptions::from_config_with(&config, &empty).unwrap_err();
        assert!(e.contains("holds no password"), "{e}");
    }

    #[test]
    fn from_config_reads_the_password_file_from_disk() {
        let dir = std::env::temp_dir().join(format!("melt-pg-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pgpass");
        std::fs::write(&path, "on-disk\n").unwrap();
        let mut pairs: Vec<(&str, String)> = full()
            .into_iter()
            .map(|(k, v)| (k, v.to_string()))
            .collect();
        pairs.push(("MELT_DB_PASSWORD_FILE", path.display().to_string()));
        let o = ConnectOptions::from_config(&Config::from_pairs(pairs.clone())).unwrap();
        assert_eq!(o.password.expose(), "on-disk");
        std::fs::remove_dir_all(&dir).unwrap();
        let e = ConnectOptions::from_config(&Config::from_pairs(pairs)).unwrap_err();
        assert!(e.starts_with("MELT_DB_PASSWORD_FILE: cannot read"), "{e}");
    }
}
