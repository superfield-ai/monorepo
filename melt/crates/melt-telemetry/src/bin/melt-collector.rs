//! `melt-collector`: the dev loop's OTLP/HTTP collector. See `docs/loop-collector.md`.
//!
//!   melt-collector seed    run the `episodes` DDL and grants as the admin, then exit
//!   melt-collector serve   receive OTLP and prune on the schedule until the process is stopped
//!   melt-collector prune   prune once and exit
//!
//! Every setting comes from the environment. Output is one JSON object per line on stdout.

use melt_core::Config;
use melt_telemetry::collector::{
    cutoff, db_options, seed, Collector, CollectorConfig, APP_ROLE_KEY, CREDENTIALS_FILE_KEY,
};
use melt_telemetry::store::Store;
use std::process::ExitCode;

fn escape(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '"' => "\\\"".chars().collect::<Vec<_>>(),
            '\\' => "\\\\".chars().collect(),
            '\n' => "\\n".chars().collect(),
            c if c.is_control() => format!("\\u{:04x}", c as u32).chars().collect(),
            c => vec![c],
        })
        .collect()
}

fn line(event: &str, fields: &[(&str, String)]) {
    let mut out = format!("{{\"event\":\"{}\"", escape(event));
    for (k, v) in fields {
        out.push_str(&format!(",\"{}\":{v}", escape(k)));
    }
    out.push('}');
    println!("{out}");
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", escape(s))
}

fn fail(message: &str) -> ExitCode {
    line("error", &[("message", quoted(message))]);
    ExitCode::from(2)
}

fn read_file(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = Config::from_env();
    match args.first().map(String::as_str) {
        Some("seed") if args.len() == 1 => {
            let admin = match db_options(&config) {
                Ok(o) => o,
                Err(e) => return fail(&e),
            };
            let role = match config.require(APP_ROLE_KEY) {
                Ok(r) => r.to_string(),
                Err(e) => return fail(&e.to_string()),
            };
            match seed(&admin, &role) {
                Ok(()) => {
                    line("seeded", &[("app_role", quoted(&role))]);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&format!("seed failed: {e}")),
            }
        }
        Some("prune") if args.len() == 1 => {
            let cfg = match CollectorConfig::from_config(&config, &read_file) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            let store = Store::new(melt_pg::Pool::new(cfg.db, 1));
            match store.prune_before(cutoff(cfg.retention)) {
                Ok(w) => {
                    line(
                        "pruned",
                        &[("spans", w.spans.to_string()), ("logs", w.logs.to_string())],
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&format!("prune failed: {e}")),
            }
        }
        Some("serve") if args.len() == 1 => {
            let cfg = match CollectorConfig::from_config(&config, &read_file) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            let (tenants, retention, interval) = (
                cfg.receiver.credentials.len(),
                cfg.retention.as_secs(),
                cfg.prune_interval.as_secs(),
            );
            let collector = match Collector::start(cfg, |result| match result {
                Ok(w) => line(
                    "pruned",
                    &[("spans", w.spans.to_string()), ("logs", w.logs.to_string())],
                ),
                Err(e) => line("prune_failed", &[("message", quoted(&e.to_string()))]),
            }) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            line(
                "listening",
                &[
                    ("addr", quoted(&collector.addr().to_string())),
                    ("credentials", tenants.to_string()),
                    ("retention_seconds", retention.to_string()),
                    ("prune_interval_seconds", interval.to_string()),
                ],
            );
            // The receiver is stateless: a stop signal ends the process and clients retry what was in flight.
            loop {
                std::thread::park();
            }
        }
        _ => fail(&format!(
            "usage: melt-collector seed | serve | prune (credentials from MELT_COLLECTOR_CREDENTIALS or {CREDENTIALS_FILE_KEY})"
        )),
    }
}
