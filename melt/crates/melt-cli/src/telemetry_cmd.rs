//! `melt telemetry trace <trace-id> [--tenant T] [--max-rows N]`: one trace's spans and logs, joined by trace
//! id, as one JSON object on standard output. The query itself lives in `anomaly::query`; this command only
//! reads the settings, builds the caller, calls it, and prints.
//!
//! The database comes from `MELT_DB_*`, the same keys `melt migrate` reads. The caller's roles come from
//! `MELT_OPERATOR_SCOPES`, the same list the runbook commands read, and the caller must hold `telemetry.read`.
//! `--tenant` binds the caller to one tenant's rows. Exit codes: 0 found, 1 no row carries the id, 2 a bad
//! argument or a database failure, 3 refused.

use melt_core::Config;
use melt_telemetry::collector::db_options;
use melt_telemetry::query::{Caller, QueryError, DEFAULT_MAX_ROWS};
use melt_telemetry::store::trace_query;

pub const NOT_FOUND: u8 = 1;
pub const ERROR: u8 = 2;
pub const REFUSED: u8 = 3;

const USAGE: &str =
    "usage: melt telemetry trace <trace-id> [--tenant T] [--max-rows N] (database from MELT_DB_*, roles from MELT_OPERATOR_SCOPES)";

struct Settings {
    trace_id: String,
    tenant: Option<String>,
    max_rows: usize,
}

fn parse(args: &[String]) -> Result<Settings, String> {
    let mut rest = args.iter();
    if rest.next().map(String::as_str) != Some("trace") {
        return Err(USAGE.into());
    }
    let mut trace_id = None;
    let mut tenant = None;
    let mut max_rows = DEFAULT_MAX_ROWS;
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--tenant" => {
                tenant = Some(rest.next().ok_or("--tenant needs a value")?.to_string());
            }
            "--max-rows" => {
                max_rows = rest
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .ok_or("--max-rows needs a positive integer")?;
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}\n{USAGE}")),
            id if trace_id.is_none() => trace_id = Some(id.to_string()),
            extra => return Err(format!("unexpected argument {extra:?}\n{USAGE}")),
        }
    }
    Ok(Settings {
        trace_id: trace_id.ok_or(USAGE)?,
        tenant,
        max_rows,
    })
}

/// Run the command. `scopes` are the caller's roles. On success the JSON trace, with a trailing newline.
pub fn cli(args: &[String], config: &Config, scopes: &[String]) -> Result<String, (u8, String)> {
    let settings = parse(args).map_err(|e| (ERROR, e))?;
    let db = db_options(config).map_err(|e| (ERROR, e))?;
    let caller = Caller {
        tenant: settings.tenant,
        roles: scopes.to_vec(),
    };
    let query = trace_query(melt_pg::Pool::new(db, 1)).with_max_rows(settings.max_rows);
    match query.trace(&caller, &settings.trace_id) {
        Ok(trace) if trace.is_empty() => Err((
            NOT_FOUND,
            format!("no span or log carries trace {}", trace.trace_id),
        )),
        Ok(trace) => Ok(format!("{}\n", trace.to_json())),
        Err(e @ QueryError::Forbidden(_)) => Err((REFUSED, e.to_string())),
        Err(e) => Err((ERROR, e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn arguments_are_parsed_and_checked() {
        let s = parse(&args("trace abc --tenant acme --max-rows 5")).unwrap();
        assert_eq!(
            (s.trace_id.as_str(), s.tenant.as_deref(), s.max_rows),
            ("abc", Some("acme"), 5)
        );
        assert_eq!(
            parse(&args("trace abc")).unwrap().max_rows,
            DEFAULT_MAX_ROWS
        );
        for bad in [
            "",
            "spans abc",
            "trace",
            "trace abc def",
            "trace abc --tenant",
            "trace abc --max-rows 0",
            "trace abc --max-rows x",
            "trace abc --bogus",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn missing_database_settings_are_an_error_not_a_refusal() {
        let config = Config::from_pairs(Vec::<(&str, String)>::new());
        let (code, msg) = cli(&args("trace abc"), &config, &["telemetry.read".into()]).unwrap_err();
        assert_eq!(code, ERROR);
        assert!(msg.contains("MELT_DB_HOST"), "{msg}");
    }
}
