//! `melt migrate`: apply the application's master seed, check the schema version, and show the data-move journal.
//!
//! ```text
//! melt migrate seed   [--file db/seed.json]   apply the seed (admin role). Refuses a database at a newer version.
//! melt migrate check  [--file db/seed.json]   exit 1 unless the database is seeded at the file's version.
//! melt migrate status [--file db/seed.json]   print the recorded version and every data move in the journal.
//! ```
//!
//! The seed file is JSON, see `melt_data::seed::parse_seed`. Connection settings come from the environment, never
//! from arguments: `MELT_DB_HOST`, `MELT_DB_PORT`, `MELT_DB_USER`, `MELT_DB_PASSWORD`, `MELT_DB_NAME`. Seed with
//! the admin role. `MELT_DB_PASSWORD_FILE` names a file that holds the password instead. It is the `_FILE` form a
//! `melt deploy` job uses, since a deploy spec refuses a password in `env` (`docs/design/deploy.md`). It wins when
//! both are set. Data moves are code (`melt_data::moves`), so the application runs them from its own job, and
//! `status` shows how far they have got.

use melt_core::Redacted;
use melt_data::moves;
use melt_data::seed::{self, SeedError};
use melt_pg::{ConnectOptions, Connection};
use std::time::Duration;

const DEFAULT_FILE: &str = "db/seed.json";

fn settings(
    env: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&str) -> Result<String, String>,
) -> Result<ConnectOptions, String> {
    let get = |k: &str| env(k).ok_or_else(|| format!("{k} is not set"));
    // The same order as the fields below, so a missing setting is named in a stable order.
    let host = get("MELT_DB_HOST")?;
    let port = get("MELT_DB_PORT")?
        .parse()
        .map_err(|_| "MELT_DB_PORT is not a port number".to_string())?;
    let user = get("MELT_DB_USER")?;
    let password = match env("MELT_DB_PASSWORD_FILE") {
        // The first line of the file, as `initdb --pwfile` reads it, so a trailing newline is not part of it.
        Some(path) => read(&path)
            .map_err(|e| format!("MELT_DB_PASSWORD_FILE: {e}"))?
            .lines()
            .next()
            .filter(|l| !l.is_empty())
            .ok_or_else(|| format!("MELT_DB_PASSWORD_FILE: {path} holds no password"))?
            .to_string(),
        None => get("MELT_DB_PASSWORD").map_err(|e| format!("{e} (or MELT_DB_PASSWORD_FILE)"))?,
    };
    Ok(ConnectOptions {
        host,
        port,
        user,
        password: Redacted::new(password),
        database: get("MELT_DB_NAME")?,
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    })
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
    let seed = seed::parse_seed(&text).map_err(|e| (2, format!("{path}: {e}")))?;
    let opts = settings(env, read).map_err(usage)?;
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

    /// `MELT_DB_PASSWORD_FILE` reads the password from a file, so a deploy job can pass it as a mounted secret.
    #[test]
    fn the_password_file_is_read_and_wins_over_the_variable() {
        let env = |k: &str| match k {
            "MELT_DB_HOST" => Some("127.0.0.1".to_string()),
            "MELT_DB_PORT" => Some("5432".to_string()),
            "MELT_DB_USER" | "MELT_DB_NAME" => Some("postgres".to_string()),
            "MELT_DB_PASSWORD" => Some("from-env".to_string()),
            "MELT_DB_PASSWORD_FILE" => Some("/run/secrets/pgpass".to_string()),
            _ => None,
        };
        let read = |p: &str| {
            assert_eq!(p, "/run/secrets/pgpass");
            Ok("from-file\n".to_string())
        };
        let opts = settings(&env, &read).unwrap();
        assert_eq!(opts.password.expose(), "from-file");
        // Without the file variable, the plain variable is used.
        let plain = |k: &str| {
            if k == "MELT_DB_PASSWORD_FILE" {
                None
            } else {
                env(k)
            }
        };
        assert_eq!(
            settings(&plain, &no_file).unwrap().password.expose(),
            "from-env"
        );
        // An unreadable or empty file is an error, never a fallback to the variable.
        assert!(settings(&env, &no_file)
            .unwrap_err()
            .contains("MELT_DB_PASSWORD_FILE"));
        let empty = |_: &str| Ok(String::new());
        assert!(settings(&env, &empty)
            .unwrap_err()
            .contains("holds no password"));
    }
}
