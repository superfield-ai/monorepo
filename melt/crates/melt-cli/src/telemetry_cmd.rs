//! `melt telemetry top|findings|search|trace|explain|changes|metrics`: the agent reading surface over the `episodes`
//! store. The queries live in `anomaly::agent`; this command only parses flags, reads the settings, builds the
//! caller, calls it, and prints. `docs/debugging.md` is the recipe.
//!
//! The database comes from melt-pg's `CONFIG_KEYS` (`MELT_DB_CREDENTIALS` and `MELT_DB_*`), read by
//! `ConnectOptions::from_config` as every command that opens the database reads them (`docs/design/pg.md`). By default
//! that is the CCSD Postgres broker's socket and no password. The caller's roles come from
//! `MELT_OPERATOR_SCOPES`, the same list the runbook commands read, and the caller must hold `telemetry.read`.
//! `--tenant` binds the caller to one tenant's rows. Every command prints one JSON object (see the `anomaly::agent`
//! module for its fields) and stays inside `--budget-bytes` (default 8192).
//!
//! Exit codes of the agent commands: 0 results, 3 none, 2 a bad request, a refusal, or a database failure.
//! `trace <id> --raw` keeps today's output and today's exit codes: 0 found, 1 no row carries the id, 2 a bad
//! argument or a database failure, 3 refused.

use melt_core::Config;
use melt_telemetry::agent::{
    parse_duration, Reply, SearchArgs, TopArgs, TraceView, DEFAULT_BUDGET,
};
use melt_telemetry::query::{Caller, QueryError, RankBy, DEFAULT_MAX_ROWS};
use melt_telemetry::rollup::DIMS;
use melt_telemetry::store::agent;

/// How long a connect may take, as `melt_telemetry::collector::db_options` sets it.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub const NOT_FOUND: u8 = 1;
pub const ERROR: u8 = 2;
pub const REFUSED: u8 = 3;
/// An agent command found nothing.
pub const NONE: u8 = 3;

const USAGE: &str = "usage: melt telemetry top|findings|search|trace|explain|changes|metrics (database from MELT_DB_*, roles from MELT_OPERATOR_SCOPES)\n\
  top [--by host,container,tenant,version,user,service,route,error_type] [--since D] [--rank-by urgency|count|rate|new|spread] [--filter key=value] [--min-severity S] [--limit N]\n\
  findings [--since D] [--service S] [--limit N]\n\
  search [--service S] [--status error] [--min-duration D] [--attr key=value] [--text T] [--since D] [--limit N] [--filter dim=value] [--host H --container C --version V --user U --route R --error-type E]\n\
  trace <trace-id> [--summary|--full|--raw] [--max-rows N]\n\
  explain <trace-id|span-id>\n\
  changes [--service S] [--since D] [--limit N]\n\
  metrics <name> [--service S] [--since D] [--limit N]\n\
  every command: [--tenant T] [--budget-bytes N] [--cursor C]";

const TRACE_USAGE: &str =
    "usage: melt telemetry trace <trace-id> [--summary|--full|--raw] [--tenant T] [--max-rows N] [--budget-bytes N] [--cursor C] (database from MELT_DB_*, roles from MELT_OPERATOR_SCOPES)";

#[derive(Debug, PartialEq)]
enum Command {
    Top(TopArgs),
    Findings {
        since_ns: i64,
        service: Option<String>,
        limit: usize,
    },
    Search(SearchArgs),
    Trace {
        id: String,
        view: TraceView,
        max_rows: usize,
    },
    Explain(String),
    Metrics {
        name: String,
        service: Option<String>,
        since_ns: i64,
        limit: usize,
    },
    Changes {
        service: Option<String>,
        since_ns: i64,
        limit: usize,
    },
}

#[derive(Debug, PartialEq)]
struct Settings {
    command: Command,
    tenant: Option<String>,
    budget: usize,
    cursor: Option<String>,
}

struct Flags<'a> {
    rest: std::slice::Iter<'a, String>,
}

impl<'a> Flags<'a> {
    fn value(&mut self, flag: &str) -> Result<&'a str, String> {
        self.rest
            .next()
            .map(String::as_str)
            .ok_or_else(|| format!("{flag} needs a value"))
    }

    fn number(&mut self, flag: &str) -> Result<usize, String> {
        self.value(flag)?
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{flag} needs a positive integer"))
    }

    fn duration(&mut self, flag: &str) -> Result<i64, String> {
        let v = self.value(flag)?;
        parse_duration(v)
            .ok_or_else(|| format!("{flag} needs a duration like 30s, 15m, 1h or 7d, not {v:?}"))
    }

    fn pair(&mut self, flag: &str) -> Result<(String, String), String> {
        let v = self.value(flag)?;
        v.split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .ok_or_else(|| format!("{flag} needs key=value, not {v:?}"))
    }
}

fn severity(text: &str) -> Option<i16> {
    match text {
        "trace" => Some(1),
        "debug" => Some(5),
        "info" => Some(9),
        "warn" => Some(13),
        "error" => Some(17),
        "fatal" => Some(21),
        n => n.parse().ok().filter(|n| (0..=24).contains(n)),
    }
}

/// The dimension a long flag names, for `search`: `--error-type` is `error_type`.
fn dimension_flag(flag: &str) -> Option<&'static str> {
    let name = flag.strip_prefix("--")?.replace('-', "_");
    DIMS.iter().find(|d| **d == name).copied()
}

fn parse(args: &[String]) -> Result<Settings, String> {
    let mut rest = args.iter();
    let name = rest.next().map(String::as_str).unwrap_or("");
    let usage = if name == "trace" { TRACE_USAGE } else { USAGE };
    let mut f = Flags { rest };
    let (mut tenant, mut cursor, mut budget) = (None, None, DEFAULT_BUDGET);
    let mut top = TopArgs::default();
    let mut rank_given = false;
    let mut search = SearchArgs::default();
    let (mut since_ns, mut limit, mut service) = (None, None, None::<String>);
    let (mut id, mut view, mut max_rows) = (None::<String>, TraceView::Summary, DEFAULT_MAX_ROWS);
    if ![
        "top", "findings", "search", "trace", "explain", "changes", "metrics",
    ]
    .contains(&name)
    {
        return Err(usage.into());
    }
    while let Some(a) = f.rest.next() {
        let flag = a.as_str();
        match (name, flag) {
            (_, "--tenant") => tenant = Some(f.value(flag)?.to_string()),
            (_, "--budget-bytes") => budget = f.number(flag)?,
            (_, "--cursor") => cursor = Some(f.value(flag)?.to_string()),
            ("top" | "findings" | "search" | "changes" | "metrics", "--since") => {
                since_ns = Some(f.duration(flag)?)
            }
            ("top" | "findings" | "search" | "changes" | "metrics", "--limit") => {
                limit = Some(f.number(flag)?)
            }
            ("findings" | "search" | "changes" | "metrics", "--service") => {
                service = Some(f.value(flag)?.to_string())
            }
            ("top", "--by") => {
                let by: Vec<String> = f.value(flag)?.split(',').map(str::to_string).collect();
                if let Some(bad) = by.iter().find(|d| !DIMS.contains(&d.as_str())) {
                    return Err(format!(
                        "unknown dimension {bad:?}; use one of {}",
                        DIMS.join(", ")
                    ));
                }
                top.by = by;
            }
            ("top", "--rank-by") => {
                let v = f.value(flag)?;
                top.rank_by = RankBy::parse(v).ok_or_else(|| {
                    format!("--rank-by needs urgency, count, rate, new or spread, not {v:?}")
                })?;
                rank_given = true;
            }
            ("top", "--min-severity") => {
                let v = f.value(flag)?;
                top.min_severity = severity(v).ok_or_else(|| {
                    format!("--min-severity needs trace, debug, info, warn, error, fatal or 0 to 24, not {v:?}")
                })?;
            }
            ("top", "--filter") => top.filters.push(f.pair(flag)?),
            ("search", "--filter") => {
                let (k, v) = f.pair(flag)?;
                let key = melt_telemetry::agent::dimension_key(&k).ok_or_else(|| {
                    format!("unknown dimension {k:?}; use one of {}", DIMS.join(", "))
                })?;
                search.attrs.push((key.into(), v));
            }
            ("search", "--status") => match f.value(flag)? {
                "error" => search.error_only = true,
                other => return Err(format!("--status needs error, not {other:?}")),
            },
            ("search", "--min-duration") => search.min_duration_ns = f.duration(flag)?,
            ("search", "--attr") => search.attrs.push(f.pair(flag)?),
            ("search", "--text") => search.text = Some(f.value(flag)?.to_string()),
            ("search", dim) if dimension_flag(dim).is_some() => {
                let d = dimension_flag(dim).unwrap_or_default();
                if d == "service" {
                    service = Some(f.value(flag)?.to_string());
                } else if d != "tenant" {
                    let key = melt_telemetry::agent::dimension_key(d).unwrap_or(d);
                    search.attrs.push((key.into(), f.value(flag)?.to_string()));
                } else {
                    return Err(
                        "--tenant binds the caller; filter another tenant with --filter tenant=T"
                            .into(),
                    );
                }
            }
            ("trace", "--summary") => view = TraceView::Summary,
            ("trace", "--full") => view = TraceView::Full,
            ("trace", "--raw") => view = TraceView::Raw,
            ("trace", "--max-rows") => max_rows = f.number(flag)?,
            (_, flag) if flag.starts_with("--") => {
                return Err(format!("unknown flag {flag}\n{usage}"))
            }
            ("trace" | "explain" | "metrics", value) if id.is_none() => {
                id = Some(value.to_string())
            }
            (_, extra) => return Err(format!("unexpected argument {extra:?}\n{usage}")),
        }
    }
    let command = match name {
        "top" => {
            if let Some(s) = since_ns {
                top.since_ns = s;
            }
            if let Some(l) = limit {
                top.limit = l;
            }
            // Where is this one error happening: the biggest place first, not the widest.
            if !rank_given && top.filters.iter().any(|(k, _)| k == "fingerprint") {
                top.rank_by = RankBy::Count;
            }
            top.cursor = cursor.clone();
            Command::Top(top)
        }
        "findings" => Command::Findings {
            since_ns: since_ns.unwrap_or(24 * 3_600_000_000_000),
            service,
            limit: limit.unwrap_or(20),
        },
        "search" => {
            search.service = service;
            if let Some(s) = since_ns {
                search.since_ns = s;
            }
            if let Some(l) = limit {
                search.limit = l;
            }
            search.cursor = cursor.clone();
            Command::Search(search)
        }
        "trace" => Command::Trace {
            id: id.ok_or(TRACE_USAGE)?,
            view,
            max_rows,
        },
        "explain" => Command::Explain(id.ok_or(USAGE)?),
        "metrics" => Command::Metrics {
            name: id.ok_or(USAGE)?,
            service,
            since_ns: since_ns.unwrap_or(3_600_000_000_000),
            limit: limit.unwrap_or(20),
        },
        _ => Command::Changes {
            service,
            since_ns: since_ns.unwrap_or(24 * 3_600_000_000_000),
            limit: limit.unwrap_or(20),
        },
    };
    Ok(Settings {
        command,
        tenant,
        budget,
        cursor,
    })
}

/// Turn a result into an exit code and the text for standard output, or into an exit code and a message.
fn finish(raw: bool, id: &str, r: Result<Reply, QueryError>) -> Result<(u8, String), (u8, String)> {
    match r {
        Ok(reply) if raw && reply.empty => Err((
            NOT_FOUND,
            format!("no span or log carries trace {}", id.to_ascii_lowercase()),
        )),
        Ok(reply) => Ok((
            if reply.empty { NONE } else { 0 },
            format!("{}\n", reply.json),
        )),
        Err(e @ QueryError::Forbidden(_)) => {
            Err((if raw { REFUSED } else { ERROR }, e.to_string()))
        }
        Err(e) => Err((ERROR, e.to_string())),
    }
}

/// The database options from melt-pg's keys, with the connect timeout. In the default `ccsd-broker` mode they hold no
/// password, and a set `MELT_DB_PASSWORD` is refused by name before any connection.
fn connect_options(config: &Config) -> Result<melt_pg::ConnectOptions, String> {
    let mut db = melt_pg::ConnectOptions::from_config(config)?;
    db.timeout = Some(CONNECT_TIMEOUT);
    Ok(db)
}

/// Run the command. `scopes` are the caller's roles. On success the exit code and the JSON, with a trailing
/// newline.
pub fn cli(
    args: &[String],
    config: &Config,
    scopes: &[String],
) -> Result<(u8, String), (u8, String)> {
    let settings = parse(args).map_err(|e| (ERROR, e))?;
    let db = connect_options(config).map_err(|e| (ERROR, e))?;
    let caller = Caller {
        tenant: settings.tenant,
        roles: scopes.to_vec(),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let agent = agent(melt_pg::Pool::new(db, 2), now).with_budget(settings.budget);
    let cursor = settings.cursor.as_deref();
    let (raw, id, result) = match settings.command {
        Command::Top(a) => (false, String::new(), agent.top(&caller, &a)),
        Command::Findings {
            since_ns,
            service,
            limit,
        } => (
            false,
            String::new(),
            agent.findings(&caller, since_ns, service.as_deref(), cursor, limit),
        ),
        Command::Search(a) => (false, String::new(), agent.search(&caller, &a)),
        Command::Trace { id, view, max_rows } => {
            let r = agent.trace(&caller, &id, view, cursor, max_rows);
            (view == TraceView::Raw, id, r)
        }
        Command::Explain(id) => {
            let r = agent.explain(&caller, &id);
            (false, id, r)
        }
        Command::Metrics {
            name,
            service,
            since_ns,
            limit,
        } => (
            false,
            String::new(),
            agent.metrics(&caller, &name, service.as_deref(), since_ns, cursor, limit),
        ),
        Command::Changes {
            service,
            since_ns,
            limit,
        } => (
            false,
            String::new(),
            agent.changes(&caller, service.as_deref(), since_ns, cursor, limit),
        ),
    };
    finish(raw, &id, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn reply(empty: bool) -> Reply {
        Reply {
            json: json!({"items": []}),
            empty,
        }
    }

    #[test]
    fn a_bare_top_is_the_default_question() {
        let s = parse(&args("top")).unwrap();
        assert_eq!(s.command, Command::Top(TopArgs::default()));
        assert_eq!(s.budget, DEFAULT_BUDGET);
        let Command::Top(t) = s.command else { panic!() };
        assert_eq!(t.by, ["service", "error_type"]);
        assert_eq!(t.limit, 10);
        assert_eq!(t.since_ns, 3_600_000_000_000);
        assert_eq!(t.rank_by, RankBy::Urgency);
    }

    #[test]
    fn top_flags_and_the_drill_form_are_parsed() {
        let s = parse(&args(
            "top --by host,version --since 15m --rank-by spread --filter service=api --min-severity error --limit 3 --budget-bytes 2048 --cursor c3 --tenant acme",
        ))
        .unwrap();
        let Command::Top(t) = s.command else { panic!() };
        assert_eq!(t.by, ["host", "version"]);
        assert_eq!(t.since_ns, 15 * 60_000_000_000);
        assert_eq!(t.rank_by, RankBy::Spread);
        assert_eq!(t.filters, [("service".to_string(), "api".to_string())]);
        assert_eq!((t.min_severity, t.limit), (17, 3));
        assert_eq!(
            (s.budget, s.cursor.as_deref(), s.tenant.as_deref()),
            (2048, Some("c3"), Some("acme"))
        );
        // The drill asks where one error is happening: the biggest place first unless told otherwise.
        let Command::Top(d) = parse(&args("top --by host --filter fingerprint=ab12"))
            .unwrap()
            .command
        else {
            panic!()
        };
        assert_eq!(d.rank_by, RankBy::Count);
        let Command::Top(d) = parse(&args(
            "top --by host --filter fingerprint=ab12 --rank-by urgency",
        ))
        .unwrap()
        .command
        else {
            panic!()
        };
        assert_eq!(d.rank_by, RankBy::Urgency);
    }

    #[test]
    fn search_accepts_the_same_dimensions_as_filters() {
        let s = parse(&args(
            "search --service api --status error --min-duration 500ms --attr http.route=/x --text boom --since 2h --limit 5 --host h1 --error-type PgError --filter version=2.0.1",
        ))
        .unwrap();
        let Command::Search(a) = s.command else {
            panic!()
        };
        assert_eq!(a.service.as_deref(), Some("api"));
        assert!(a.error_only);
        assert_eq!(a.min_duration_ns, 500_000_000);
        assert_eq!(a.text.as_deref(), Some("boom"));
        assert_eq!((a.since_ns, a.limit), (2 * 3_600_000_000_000, 5));
        assert_eq!(
            a.attrs,
            [
                ("http.route".to_string(), "/x".to_string()),
                ("host.name".to_string(), "h1".to_string()),
                ("exception.type".to_string(), "PgError".to_string()),
                ("service.version".to_string(), "2.0.1".to_string()),
            ]
        );
    }

    #[test]
    fn metrics_takes_a_name_a_service_and_a_window() {
        let Command::Metrics {
            name,
            service,
            since_ns,
            limit,
        } = parse(&args(
            "metrics system.cpu.utilization --service api --since 6h --limit 5",
        ))
        .unwrap()
        .command
        else {
            panic!("not metrics");
        };
        assert_eq!(name, "system.cpu.utilization");
        assert_eq!(service.as_deref(), Some("api"));
        assert_eq!(since_ns, 6 * 3_600_000_000_000);
        assert_eq!(limit, 5);
        assert!(parse(&args("metrics")).is_err(), "a name is required");
        assert!(parse(&args("metrics a b")).is_err());
        assert!(parse(&args("metrics a --by host")).is_err());
    }

    #[test]
    fn trace_views_and_the_other_commands_are_parsed() {
        let view = |s: &str| match parse(&args(s)).unwrap().command {
            Command::Trace { view, .. } => view,
            _ => panic!(),
        };
        assert_eq!(view("trace abc"), TraceView::Summary);
        assert_eq!(view("trace abc --summary"), TraceView::Summary);
        assert_eq!(view("trace abc --full"), TraceView::Full);
        assert_eq!(view("trace --raw abc"), TraceView::Raw);
        let Command::Trace { max_rows, .. } =
            parse(&args("trace abc --max-rows 5")).unwrap().command
        else {
            panic!()
        };
        assert_eq!(max_rows, 5);
        assert_eq!(
            parse(&args("explain abc")).unwrap().command,
            Command::Explain("abc".into())
        );
        assert_eq!(
            parse(&args("changes --service db --since 7d --limit 4"))
                .unwrap()
                .command,
            Command::Changes {
                service: Some("db".into()),
                since_ns: 7 * 86_400_000_000_000,
                limit: 4
            }
        );
        assert_eq!(
            parse(&args("findings --since 30m --service api"))
                .unwrap()
                .command,
            Command::Findings {
                since_ns: 30 * 60_000_000_000,
                service: Some("api".into()),
                limit: 20
            }
        );
    }

    #[test]
    fn bad_arguments_are_refused_with_the_usage() {
        for bad in [
            "",
            "spans abc",
            "trace",
            "trace abc def",
            "trace abc --tenant",
            "trace abc --max-rows 0",
            "trace abc --max-rows x",
            "trace abc --bogus",
            "explain",
            "top --by nope",
            "top --since soon",
            "top --since 0m",
            "top --rank-by luck",
            "top --filter service",
            "top --min-severity loud",
            "top --limit 0",
            "top --budget-bytes -4",
            "top extra",
            "findings --status error",
            "search --status ok",
            "search --tenant",
            "search --filter nope=1",
            "changes --by host",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
        assert!(parse(&args("trace abc --bogus"))
            .unwrap_err()
            .contains("usage: melt telemetry trace"));
        assert!(parse(&args(""))
            .unwrap_err()
            .contains("melt telemetry top|findings"));
    }

    #[test]
    fn exit_codes_follow_the_contract() {
        // Agent commands: 0 results, 3 none, 2 bad request, refusal, or failure.
        assert_eq!(finish(false, "", Ok(reply(false))).unwrap().0, 0);
        let (code, text) = finish(false, "", Ok(reply(true))).unwrap();
        assert_eq!(code, 3);
        assert!(text.ends_with('\n') && text.contains("items"));
        let bad = QueryError::InvalidQuery(vec!["x".into()]);
        assert_eq!(finish(false, "", Err(bad)).unwrap_err().0, 2);
        let refused = QueryError::Forbidden("no".into());
        assert_eq!(finish(false, "", Err(refused.clone())).unwrap_err().0, 2);
        // The raw trace keeps its own: 1 not found, 3 refused.
        assert_eq!(
            finish(true, "ABC", Ok(reply(true))).unwrap_err(),
            (1, "no span or log carries trace abc".into())
        );
        assert_eq!(finish(true, "", Err(refused)).unwrap_err().0, 3);
        assert_eq!(finish(true, "", Ok(reply(false))).unwrap().0, 0);
    }

    #[test]
    fn missing_database_settings_are_an_error_not_a_refusal() {
        let config = Config::from_pairs(Vec::<(&str, String)>::new());
        for cmd in [
            "trace abc",
            "top",
            "findings",
            "search",
            "explain abc",
            "changes",
            "metrics system.cpu.utilization",
        ] {
            let (code, msg) = cli(&args(cmd), &config, &["telemetry.read".into()]).unwrap_err();
            assert_eq!(code, ERROR, "{cmd}");
            assert!(msg.contains("MELT_DB_HOST"), "{msg}");
        }
    }

    fn db_config(pairs: &[(&str, &str)]) -> Config {
        Config::from_pairs(pairs.iter().map(|(k, v)| (*k, v.to_string())))
    }

    const BROKER: [(&str, &str); 4] = [
        ("MELT_DB_HOST", "/srv/ccsd/app/pg"),
        ("MELT_DB_PORT", "5432"),
        ("MELT_DB_USER", "app_rw"),
        ("MELT_DB_NAME", "superfield_app"),
    ];

    /// The default mode, unset or named: the broker's socket, no password, and the 30 second connect timeout.
    #[test]
    fn the_broker_mode_needs_no_password() {
        for mode in [None, Some("ccsd-broker")] {
            let mut pairs = BROKER.to_vec();
            pairs.extend(mode.map(|m| ("MELT_DB_CREDENTIALS", m)));
            let db = connect_options(&db_config(&pairs)).unwrap();
            assert_eq!(db.host, "/srv/ccsd/app/pg", "{mode:?}");
            assert_eq!(db.password.expose(), "", "{mode:?}");
            assert_eq!(db.timeout, Some(CONNECT_TIMEOUT), "{mode:?}");
        }
    }

    /// A password in broker mode is refused by name before any connection, with melt-pg's message.
    #[test]
    fn the_broker_mode_refuses_a_password() {
        let mut pairs = BROKER.to_vec();
        pairs.push(("MELT_DB_PASSWORD", "pw"));
        let (code, msg) =
            cli(&args("top"), &db_config(&pairs), &["telemetry.read".into()]).unwrap_err();
        assert_eq!(code, ERROR);
        assert!(
            msg.starts_with(
                "MELT_DB_PASSWORD is refused unless MELT_DB_CREDENTIALS=ccsd-env-lower-security"
            ),
            "{msg}"
        );
    }

    /// The lower-security opt-in needs the password, and the broker mode needs an absolute socket directory.
    #[test]
    fn the_opt_in_needs_a_password_and_the_broker_an_absolute_host() {
        let scopes = ["telemetry.read".to_string()];
        let mut pairs = BROKER.to_vec();
        pairs.push(("MELT_DB_CREDENTIALS", "ccsd-env-lower-security"));
        let (code, msg) = cli(&args("top"), &db_config(&pairs), &scopes).unwrap_err();
        assert_eq!(code, ERROR);
        assert!(msg.contains("MELT_DB_PASSWORD"), "{msg}");

        pairs.push(("MELT_DB_PASSWORD", "pw"));
        let db = connect_options(&db_config(&pairs)).unwrap();
        assert_eq!(db.password.expose(), "pw");
        assert_eq!(db.timeout, Some(CONNECT_TIMEOUT));

        let mut relative = BROKER.to_vec();
        relative[0] = ("MELT_DB_HOST", "srv/ccsd/app/pg");
        let (code, msg) = cli(&args("top"), &db_config(&relative), &scopes).unwrap_err();
        assert_eq!(code, ERROR);
        assert!(msg.starts_with("MELT_DB_HOST"), "{msg}");
    }
}
