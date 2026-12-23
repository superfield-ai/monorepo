//! `melt migrate`: make the database match the application's schema file, check the schema version, and show what
//! the migration left and how far the data moves got.
//!
//! ```text
//! melt migrate schema [--file db/schema.json]   migrate the schema (admin role). Refuses a database at a newer version.
//! melt migrate check  [--file db/schema.json]   exit 1 unless the database is migrated at the file's version.
//! melt migrate status [--file db/schema.json]   print the recorded version, what a run would change or leave, and
//!                                               every data move in the journal. It changes nothing.
//! ```
//!
//! The schema file is JSON, see `melt_data::converge::parse_with`: the wanted schema only. Its `include` names the
//! Melt crates whose tables belong to it (`melt_seed_includes`, which an app links too), so an app copies no DDL text
//! and no table of names. The old names, `melt migrate seed` and `db/seed.json`, work for one more release and print
//! a warning. Connection settings come from the environment, never
//! from arguments, through `melt_pg::ConnectOptions::from_config`, so an application command reads them the same way
//! (`docs/design/pg.md`, "Connection settings"). Migrate with the admin role. By default `MELT_DB_HOST` and `MELT_DB_PORT`
//! name the CCSD Postgres broker's socket, and this process holds no password. The lower-security opt-in is
//! `MELT_DB_CREDENTIALS=ccsd-env-lower-security`, where CCSD sets `MELT_DB_PASSWORD` at activation.
//! `MELT_DB_PASSWORD_FILE` is refused by name: a password never comes from a file. Data moves are code
//! (`melt_data::moves`), so the application runs them from its own job, and `status` shows how far they have got.

use melt_core::Config;
use melt_data::converge::{self, Error, Report, Schema};
use melt_data::moves;
use melt_pg::{ConnectOptions, Connection, CONFIG_KEYS};
use std::time::Duration;

const DEFAULT_FILE: &str = "db/schema.json";
/// The name the schema file had. Read for one more release when `db/schema.json` is absent.
const OLD_FILE: &str = "db/seed.json";
const USAGE: &str = "usage: melt migrate schema|check|status [--file db/schema.json]";

/// Read the schema file the way an app does: `include` resolves through `melt_seed_includes`, the one table an app
/// links too, so `melt migrate` keeps no table of its own. An unknown or repeated name is refused here, before any
/// connection.
pub fn parse(text: &str) -> Result<Schema, Error> {
    melt_seed_includes::parse_schema(text)
}

/// The connection settings, through `melt_pg::ConnectOptions::from_config`, so an application command that opens the
/// same database reads the same keys with the same rules. It reads no file.
fn settings(env: &dyn Fn(&str) -> Option<String>) -> Result<ConnectOptions, String> {
    let config = Config::from_pairs(CONFIG_KEYS.iter().filter_map(|k| env(k).map(|v| (*k, v))));
    let mut opts = ConnectOptions::from_config(&config)?;
    opts.timeout = Some(Duration::from_secs(30));
    Ok(opts)
}

/// The file to read and its text. Warnings about old names go to `warn`.
fn schema_file(
    args: &[String],
    read: &dyn Fn(&str) -> Result<String, String>,
    warn: &dyn Fn(&str),
) -> Result<(String, String), String> {
    let renamed = |path: &str| {
        if std::path::Path::new(path).file_name() == std::path::Path::new(OLD_FILE).file_name() {
            warn(&format!(
                "warning: {path}: db/seed.json is renamed db/schema.json. The old name is read for one more release"
            ));
        }
    };
    match args {
        [] => match read(DEFAULT_FILE) {
            Ok(text) => Ok((DEFAULT_FILE.into(), text)),
            Err(missing) => match read(OLD_FILE) {
                Ok(text) => {
                    renamed(OLD_FILE);
                    Ok((OLD_FILE.into(), text))
                }
                Err(_) => Err(missing),
            },
        },
        [flag, path] if flag == "--file" => {
            let text = read(path)?;
            renamed(path);
            Ok((path.clone(), text))
        }
        _ => Err(USAGE.into()),
    }
}

/// What was left, one line each.
fn left(report: &Report) -> String {
    report.left.iter().map(|l| format!("left: {l}\n")).collect()
}

/// Run the command. Returns the text to print, or an exit code and a message. `env` reads an environment variable,
/// `read` reads a file and `warn` prints a warning, so a test can run it without any of them.
pub fn cli(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&str) -> Result<String, String>,
    warn: &dyn Fn(&str),
) -> Result<String, (i32, String)> {
    let usage = |m: String| (2, m);
    let (sub, rest) = args.split_first().ok_or_else(|| usage(USAGE.into()))?;
    if sub == "seed" {
        warn("warning: `melt migrate seed` is renamed `melt migrate schema`. The old name works for one more release");
    }
    if !matches!(sub.as_str(), "schema" | "seed" | "check" | "status") {
        return Err(usage(USAGE.into()));
    }
    let (path, text) = schema_file(rest, read, warn).map_err(usage)?;
    let schema = parse(&text).map_err(|e| (2, format!("{path}: {e}")))?;
    let opts = settings(env).map_err(usage)?;
    let mut conn = Connection::connect(&opts).map_err(|e| (1, format!("cannot connect: {e}")))?;
    let fail = |e: Error| (1, e.to_string());

    match sub.as_str() {
        "schema" | "seed" => {
            let done = converge::apply(&mut conn, &schema).map_err(fail)?;
            let mut out = left(&done);
            out.push_str(&if done.changed {
                format!("schema: migrated to version {}\n", done.version)
            } else {
                format!("schema: up to date at version {}\n", done.version)
            });
            Ok(out)
        }
        "check" => {
            converge::check_version(&mut conn, schema.version).map_err(fail)?;
            Ok(format!("schema: at version {}\n", schema.version))
        }
        _ => {
            let recorded = converge::recorded_version(&mut conn).map_err(|e| (1, e.to_string()))?;
            let mut out = match recorded {
                Some(v) => format!("schema version: {v} (file: {})\n", schema.version),
                None => format!("schema version: not migrated (file: {})\n", schema.version),
            };
            // A newer database is reported by its version alone: an older file has nothing to say about it.
            if recorded.is_none_or(|v| v <= schema.version) {
                let found = converge::inspect(&mut conn, &schema).map_err(fail)?;
                for statement in &found.statements {
                    let line = statement.split_whitespace().collect::<Vec<_>>().join(" ");
                    out.push_str(&format!("pending: {line}\n"));
                }
                out.push_str(&left(&found));
            }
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

    fn quiet(_: &str) {}

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn usage_errors_exit_two_before_any_connection() {
        let seed = |_: &str| Ok(r#"{"version":1,"statements":[]}"#.to_string());
        for (a, read) in [
            (args(&[]), &seed as &dyn Fn(&str) -> Result<String, String>),
            (args(&["frobnicate"]), &seed),
            (args(&["schema", "--wrong", "x"]), &seed),
            (args(&["schema"]), &no_file),
        ] {
            let e = cli(&a, &no_env, read, &quiet).unwrap_err();
            assert_eq!(e.0, 2, "{a:?}: {}", e.1);
        }
        // A bad seed file is refused as invalid, without a connection.
        let bad = |_: &str| Ok(r#"{"version":1,"statements":["DROP TABLE t"]}"#.to_string());
        let e = cli(&args(&["schema"]), &no_env, &bad, &quiet).unwrap_err();
        assert_eq!(e.0, 2);
        assert!(e.1.contains("DROP is refused"), "{}", e.1);
        // Missing settings name the variable.
        let ok = |_: &str| Ok(r#"{"version":1,"statements":[]}"#.to_string());
        let e = cli(&args(&["schema"]), &no_env, &ok, &quiet).unwrap_err();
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
            assert_eq!(p, "db/schema.json", "melt migrate read {p}");
            ok(p)
        };
        let e = cli(&args(&["schema"]), &file, &only_seed, &quiet).unwrap_err();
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

    /// Parity: an app that parses its seed with the library's resolver and `melt migrate` resolve every name to the
    /// same DDL, in the same order. The defeat run gives `parse` a private table with one name changed, and this
    /// test fails on that name.
    #[test]
    fn an_app_side_parse_and_melt_migrate_resolve_every_include_alike() {
        use melt_seed_includes::{layer_two, INCLUDES};
        let names: Vec<&str> = INCLUDES.iter().map(|(n, _)| *n).collect();
        let mut lists: Vec<Vec<&str>> = names.iter().map(|n| vec![*n]).collect();
        lists.push(names.clone());
        lists.push(names.iter().rev().copied().collect());
        for list in lists {
            let quoted: Vec<String> = list.iter().map(|n| format!("{n:?}")).collect();
            let text = format!(
                r#"{{"version": 1, "include": [{}], "statements": ["CREATE TABLE app_t (id BIGINT PRIMARY KEY)"]}}"#,
                quoted.join(", ")
            );
            let app = converge::parse_with(&text, &layer_two)
                .unwrap_or_else(|e| panic!("app side, {list:?}: {e}"));
            let migrate = parse(&text).unwrap_or_else(|e| panic!("melt migrate, {list:?}: {e}"));
            assert_eq!(app.version, migrate.version, "{list:?}");
            assert_eq!(app.statements, migrate.statements, "{list:?}");
            let included: usize = list.iter().map(|n| layer_two(n).unwrap().len()).sum();
            assert_eq!(migrate.statements.len(), included + 1, "{list:?}");
        }
    }

    /// Unknown and repeated names are usage errors, before any connection.
    #[test]
    fn an_unknown_or_repeated_include_is_refused_before_any_connection() {
        for (text, want) in [
            (
                r#"{"version":1,"include":["melt-nope"],"statements":[]}"#,
                "unknown include",
            ),
            (
                r#"{"version":1,"include":["melt-queue","melt-queue"],"statements":[]}"#,
                "included twice",
            ),
        ] {
            let read = |_: &str| Ok(text.to_string());
            // `broker_env` names a socket no test serves, so reaching a connection would be exit 1, not 2.
            let e = cli(&args(&["schema"]), &broker_env, &read, &quiet).unwrap_err();
            assert_eq!(e.0, 2, "{}", e.1);
            assert!(e.1.contains(want), "{}", e.1);
        }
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

    /// The old file name is read when the new one is absent, and both old names warn.
    #[test]
    fn the_old_names_still_work_and_warn() {
        let warned = std::cell::RefCell::new(Vec::new());
        let warn = |w: &str| warned.borrow_mut().push(w.to_string());
        let old_only = |p: &str| match p {
            "db/seed.json" => Ok(r#"{"version":1,"statements":[]}"#.to_string()),
            _ => Err(format!("cannot read {p}")),
        };
        // It reaches the settings check, so the file was read and parsed.
        let e = cli(&args(&["seed"]), &no_env, &old_only, &warn).unwrap_err();
        assert!(e.1.contains("MELT_DB_HOST"), "{}", e.1);
        let seen = warned.borrow().join("\n");
        assert!(
            seen.contains("`melt migrate seed` is renamed `melt migrate schema`"),
            "{seen}"
        );
        assert!(
            seen.contains("db/seed.json is renamed db/schema.json"),
            "{seen}"
        );
        // The new names say nothing, and a missing file names the new one.
        warned.borrow_mut().clear();
        let both = |_: &str| Ok(r#"{"version":1,"statements":[]}"#.to_string());
        let _ = cli(&args(&["schema"]), &no_env, &both, &warn);
        assert!(warned.borrow().is_empty(), "{:?}", warned.borrow());
        let e = cli(&args(&["schema"]), &no_env, &no_file, &warn).unwrap_err();
        assert_eq!(e, (2, "cannot read db/schema.json".to_string()));
    }
}
