//! `melt migrate`: apply the application's master seed, check the schema version, and show the data-move journal.
//!
//! ```text
//! melt migrate seed   [--file db/seed.json]   apply the seed (admin role). Refuses a database at a newer version.
//! melt migrate check  [--file db/seed.json]   exit 1 unless the database is seeded at the file's version.
//! melt migrate status [--file db/seed.json]   print the recorded version and every data move in the journal.
//! ```
//!
//! The seed file is JSON, see `melt_data::seed::parse_seed_with`. Its `include` names the Melt crates whose layer-two
//! DDL the seed applies before its own statements ([`layer_two`]), so an app copies no DDL text. Connection settings come from the environment, never
//! from arguments, through `melt_pg::ConnectOptions::from_config`, so an application command reads them the same way
//! (`docs/design/pg.md`, "Connection settings"). Seed with the admin role. By default `MELT_DB_HOST` and `MELT_DB_PORT`
//! name the CCSD Postgres broker's socket, and this process holds no password. The lower-security opt-in is
//! `MELT_DB_CREDENTIALS=ccsd-env-lower-security`, where CCSD sets `MELT_DB_PASSWORD` at activation.
//! `MELT_DB_PASSWORD_FILE` is refused by name: a password never comes from a file. Data moves are code
//! (`melt_data::moves`), so the application runs them from its own job, and `status` shows how far they have got.

use melt_core::Config;
use melt_data::moves;
use melt_data::seed::{self, SeedError};
use melt_pg::{ConnectOptions, Connection, CONFIG_KEYS};
use std::time::Duration;

const DEFAULT_FILE: &str = "db/seed.json";

/// The layer-two DDL a seed file may `include`, by name. Each is the crate's own constant, so a pin bump brings its
/// tables with it. The app's seed `version` still moves with every schema change, an included one too.
pub const INCLUDES: &[(&str, &[&str])] = &[
    (
        "melt-auth/authenticator",
        melt_auth::authenticator::AUTH_DDL,
    ),
    ("melt-auth/password", melt_auth::password::PASSWORD_DDL),
    ("melt-auth/passkey", melt_auth::passkey::PASSKEY_DDL),
    ("melt-queue", melt_queue::QUEUE_DDL),
];

/// The statements `include` names `name`, or `None` for a name `melt migrate` does not know.
pub fn layer_two(name: &str) -> Option<&'static [&'static str]> {
    INCLUDES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, ddl)| *ddl)
}

/// The connection settings, through `melt_pg::ConnectOptions::from_config`, so an application command that opens the
/// same database reads the same keys with the same rules. It reads no file.
fn settings(env: &dyn Fn(&str) -> Option<String>) -> Result<ConnectOptions, String> {
    let config = Config::from_pairs(CONFIG_KEYS.iter().filter_map(|k| env(k).map(|v| (*k, v))));
    let mut opts = ConnectOptions::from_config(&config)?;
    opts.timeout = Some(Duration::from_secs(30));
    Ok(opts)
}

fn seed_file(args: &[String]) -> Result<&str, String> {
    match args {
        [] => Ok(DEFAULT_FILE),
        [flag, path] if flag == "--file" => Ok(path),
        _ => Err("usage: melt migrate seed|check|status [--file db/seed.json]".into()),
    }
}

/// Run the command. Returns the text to print, or an exit code and a message. `env` reads an environment variable
/// and `read` reads a file, so a test can run it without either.
pub fn cli(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&str) -> Result<String, String>,
) -> Result<String, (i32, String)> {
    let usage = |m: String| (2, m);
    let (sub, rest) = args.split_first().ok_or_else(|| {
        usage("usage: melt migrate seed|check|status [--file db/seed.json]".into())
    })?;
    let path = seed_file(rest).map_err(usage)?;
    let text = read(path).map_err(usage)?;
    let seed = seed::parse_seed_with(&text, &layer_two).map_err(|e| (2, format!("{path}: {e}")))?;
    let opts = settings(env).map_err(usage)?;
    let mut conn = Connection::connect(&opts).map_err(|e| (1, format!("cannot connect: {e}")))?;
    let fail = |e: SeedError| (1, e.to_string());

    match sub.as_str() {
        "seed" => {
            let done = seed::apply(&mut conn, &seed).map_err(fail)?;
            Ok(if done.changed {
                format!("schema: seeded to version {}\n", done.version)
            } else {
                format!("schema: up to date at version {}\n", done.version)
            })
        }
        "check" => {
            seed::check_version(&mut conn, seed.version).map_err(fail)?;
            Ok(format!("schema: at version {}\n", seed.version))
        }
        "status" => {
            let recorded = seed::recorded_version(&mut conn).map_err(|e| (1, e.to_string()))?;
            let mut out = match recorded {
                Some(v) => format!("schema version: {v} (file: {})\n", seed.version),
                None => format!("schema version: not seeded (file: {})\n", seed.version),
            };
            if recorded.is_some() {
                let journal = moves::status(&mut conn).map_err(|e| (1, e.to_string()))?;
                if journal.is_empty() {
                    out.push_str("data moves: none\n");
                }
                for m in journal {
                    out.push_str(&format!(
                        "data move {}: {:?}, {} rows in {} batches{}\n",
                        m.id,
                        m.state,
                        m.rows_done,
                        m.batches,
                        m.error.map(|e| format!(", error: {e}")).unwrap_or_default()
                    ));
                }
            }
            Ok(out)
        }
        _ => Err(usage(
            "usage: melt migrate seed|check|status [--file db/seed.json]".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn no_file(p: &str) -> Result<String, String> {
        Err(format!("cannot read {p}"))
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn usage_errors_exit_two_before_any_connection() {
        let seed = |_: &str| Ok(r#"{"version":1,"statements":[]}"#.to_string());
        for (a, read) in [
            (args(&[]), &seed as &dyn Fn(&str) -> Result<String, String>),
            (args(&["frobnicate"]), &seed),
            (args(&["seed", "--wrong", "x"]), &seed),
            (args(&["seed"]), &no_file),
        ] {
            let e = cli(&a, &no_env, read).unwrap_err();
            assert_eq!(e.0, 2, "{a:?}: {}", e.1);
        }
        // A bad seed file is refused as invalid, without a connection.
        let bad = |_: &str| Ok(r#"{"version":1,"statements":["DROP TABLE t"]}"#.to_string());
        let e = cli(&args(&["seed"]), &no_env, &bad).unwrap_err();
        assert_eq!(e.0, 2);
        assert!(e.1.contains("DropTableIfEmpty"), "{}", e.1);
        // Missing settings name the variable.
        let ok = |_: &str| Ok(r#"{"version":1,"statements":[]}"#.to_string());
        let e = cli(&args(&["seed"]), &no_env, &ok).unwrap_err();
        assert!(e.1.contains("MELT_DB_HOST"), "{}", e.1);
    }

    fn broker_env(k: &str) -> Option<String> {
        match k {
            "MELT_DB_HOST" => Some("/srv/ccsd/pg".to_string()),
            "MELT_DB_PORT" => Some("6544".to_string()),
            "MELT_DB_USER" | "MELT_DB_NAME" => Some("app_admin".to_string()),
            _ => None,
        }
    }

    /// `melt migrate` takes the same path as `melt_pg`: the broker by default, with no password.
    #[test]
    fn the_default_is_the_ccsd_broker_with_no_password() {
        let opts = settings(&broker_env).unwrap();
        assert_eq!(opts.host, "/srv/ccsd/pg");
        assert_eq!(opts.port, 6544);
        assert_eq!(opts.password.expose(), "");
        assert_eq!(opts.timeout, Some(Duration::from_secs(30)));
    }

    /// The defeat run of the feature: read `MELT_DB_PASSWORD_FILE` again and this test fails.
    #[test]
    fn the_password_file_and_an_unopted_password_are_refused_by_name() {
        let ok = |_: &str| Ok(r#"{"version":1,"statements":[]}"#.to_string());
        let file = |k: &str| match k {
            "MELT_DB_PASSWORD_FILE" => Some("/srv/secrets/pgpass".to_string()),
            _ => broker_env(k),
        };
        let e = settings(&file).unwrap_err();
        assert!(e.starts_with("MELT_DB_PASSWORD_FILE is refused"), "{e}");
        // Before any connection, and never a read of the file.
        let only_seed = |p: &str| {
            assert_eq!(p, "db/seed.json", "melt migrate read {p}");
            ok(p)
        };
        let e = cli(&args(&["seed"]), &file, &only_seed).unwrap_err();
        assert_eq!(e.0, 2);
        assert!(
            e.1.starts_with("MELT_DB_PASSWORD_FILE is refused"),
            "{}",
            e.1
        );
        // A password in the environment without the opt-in.
        let plain = |k: &str| match k {
            "MELT_DB_PASSWORD" => Some("hunter2".to_string()),
            _ => broker_env(k),
        };
        let e = settings(&plain).unwrap_err();
        assert!(e.starts_with("MELT_DB_PASSWORD is refused unless"), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
    }

    /// Every name `include` takes resolves to its crate's own DDL, and that DDL passes the seed's rules.
    #[test]
    fn every_include_resolves_to_its_crates_ddl_and_validates() {
        for (name, ddl) in INCLUDES {
            assert_eq!(layer_two(name), Some(*ddl), "{name}");
            let text = format!(r#"{{"version": 1, "include": ["{name}"], "statements": []}}"#);
            let seed =
                seed::parse_seed_with(&text, &layer_two).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(seed.statements.len(), ddl.len(), "{name}");
        }
        assert_eq!(layer_two("melt-auth/nothing"), None);
        // An unknown include is a usage error, before any connection.
        let unknown =
            |_: &str| Ok(r#"{"version":1,"include":["melt-nope"],"statements":[]}"#.to_string());
        let e = cli(&args(&["seed"]), &no_env, &unknown).unwrap_err();
        assert_eq!(e.0, 2);
        assert!(e.1.contains("unknown include"), "{}", e.1);
    }

    /// The lower-security opt-in reads the password CCSD set.
    #[test]
    fn the_opt_in_reads_the_password_ccsd_set() {
        let env = |k: &str| match k {
            "MELT_DB_CREDENTIALS" => Some("ccsd-env-lower-security".to_string()),
            "MELT_DB_HOST" => Some("127.0.0.1".to_string()),
            "MELT_DB_PORT" => Some("6000".to_string()),
            "MELT_DB_USER" | "MELT_DB_NAME" => Some("postgres".to_string()),
            "MELT_DB_PASSWORD" => Some("set-by-ccsd".to_string()),
            _ => None,
        };
        assert_eq!(settings(&env).unwrap().password.expose(), "set-by-ccsd");
        // Even opted in, a password file is refused.
        let with_file = |k: &str| match k {
            "MELT_DB_PASSWORD_FILE" => Some("/srv/secrets/pgpass".to_string()),
            _ => env(k),
        };
        assert!(settings(&with_file)
            .unwrap_err()
            .starts_with("MELT_DB_PASSWORD_FILE is refused"));
    }
}
